//! Local REST API. One process, arbitrarily many concurrent requests.
//!
//! Why HTTP rather than a line protocol over stdio: multiplexing and
//! cancellation come for free here — one connection per request, aborting means
//! dropping the connection. Over stdio both would have to be built by hand. And
//! SSE is the format arriving from upstream anyway.
//!
//! # Paths
//!
//! The layout follows one rule: **one prefix, one exposure decision.** A reverse
//! proxy should get by with a single rule per surface, and whatever does not sit
//! under a released prefix stays inside automatically.
//!
//! | Prefix | Content | exposable |
//! |---|---|---|
//! | `/v1/*` | OpenAI-compatible (`models`, `chat/completions`, `responses`) | yes |
//! | `/wire/v1/*` | our own vocabulary (`wire::Event`) | yes |
//! | `/health`, `/ready`, `/metrics`, `/metrics/prometheus` | operations, probes | **no** |
//!
//! `/v1` deliberately sits at the root rather than under `/api/openai/v1`: some
//! clients take a host and append `/v1/chat/completions` themselves. `/wire/v1`
//! is versioned from the start, because `wire::Event` is still moving.
//!
//! ```nginx
//! location /v1/      { proxy_pass http://127.0.0.1:8080; }
//! location /wire/v1/ { proxy_pass http://127.0.0.1:8080; }
//! location /         { return 404; }   # probes and metrics stay inside
//! ```
//!
//! # Access control
//!
//! See [`crate::listen`]. In short: on a unix socket the file permissions are the
//! access control, on TCP they are named API keys — and TCP without keys refuses
//! to start.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::Result;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Sse;
use axum::response::sse::Event as SseEvent;
use axum::response::sse::KeepAlive;
use axum::routing::get;
use axum::routing::post;
use codex_login::AuthManager;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;

use crate::auth;
use crate::auth_recovery::AuthHealth;
use crate::client::Client;
use crate::listen::ApiKeys;
use crate::listen::Listen;
use crate::metrics::Metrics;
use crate::metrics::SURFACE_CHAT;
use crate::metrics::SURFACE_RESPONSES;
use crate::metrics::SURFACE_WIRE;
use crate::request_body::DecodedJson;
use crate::request_body::decode_json;
use crate::wire::ServerInfo;
use crate::wire::ServiceInfo;
use crate::wire::StreamRequest;

/// Keep this aligned with the reverse proxy's `client_max_body_size 32m`.
///
/// Axum's JSON extractor otherwise stops at its 2 MiB default, which makes the
/// wrapper the hidden bottleneck for long conversations after nginx accepted
/// them already.
const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Keep reverse proxies and clients from mistaking a long upstream thinking
/// pause for a dead SSE connection. Comments are invisible to SSE consumers and
/// Axum only emits one after the stream itself has been quiet for this interval.
const SSE_KEEP_ALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

fn sse_keep_alive() -> KeepAlive {
    KeepAlive::new()
        .interval(SSE_KEEP_ALIVE_INTERVAL)
        .text("keep-alive")
}

fn request_json<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: Bytes,
) -> Result<DecodedJson<T>, Box<axum::response::Response>> {
    decode_json(headers, body, MAX_REQUEST_BODY_BYTES).map_err(|err| {
        Box::new(error(
            err.status,
            &err.message,
            "invalid_request_error",
            Some("invalid_request_body"),
        ))
    })
}

#[path = "image_api.rs"]
mod image_api;

#[derive(Clone)]
struct AppState {
    client: Client,
    manager: Arc<AuthManager>,
    auth_health: Arc<AuthHealth>,
    keys: ApiKeys,
    metrics: Arc<Metrics>,
}

pub struct ServeConfig {
    pub listen: Listen,
    pub keys: ApiKeys,
    pub server_info: Option<PathBuf>,
    /// How often a sign-in URL is logged while the service cannot work.
    /// `None` disables it.
    pub login_reminder: Option<std::time::Duration>,
}

pub async fn run(config: ServeConfig) -> Result<()> {
    let ServeConfig {
        listen,
        keys,
        server_info,
        login_reminder,
    } = config;

    // Before anything else: an unsafe combination must not even start listening.
    crate::listen::validate(&listen, &keys)?;

    let manager = auth::auth_manager().await?;
    let auth_health = Arc::new(AuthHealth::default());

    // Runs alongside the server: while not signed in, a sign-in URL goes to the
    // log at regular intervals, and the login completes as soon as somebody
    // confirms the code. Replaces a login endpoint along with its attack surface
    // — see auth::login_reminder.
    if let Some(interval) = login_reminder {
        tokio::spawn(auth::login_reminder(
            manager.clone(),
            auth_health.clone(),
            interval,
        ));
    }

    let catalogue = Arc::new(crate::catalog_cache::CatalogCache::new(
        auth::home()?.join("model-catalogue-v1.json"),
    ));
    let client = Client::with_auth_health(
        manager.clone(),
        auth_health.clone(),
        catalogue,
        crate::client::catalog_byte_limit()?,
    );
    let _catalogue_refresh = tokio::spawn(client.clone().refresh_catalogue_loop());
    let state = AppState {
        client,
        manager,
        auth_health,
        keys,
        metrics: Arc::new(Metrics::new()),
    };

    let wire_api = Router::new()
        .route("/info", get(info))
        .route("/whoami", get(whoami))
        .route("/usage", get(usage))
        .route("/models", get(models))
        .route("/responses", post(responses));

    // OpenAI-compatible.
    let openai_api = Router::new()
        .route("/models", get(openai_models))
        .route("/chat/completions", post(openai_chat_completions))
        .route("/responses", post(openai_responses))
        .route("/images/generations", post(image_api::generate))
        .route("/images/edits", post(image_api::edit));

    let app = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/metrics/prometheus", get(prometheus_metrics))
        .nest("/wire/v1", wire_api)
        .nest("/v1", openai_api)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .with_state(state);

    match listen {
        Listen::Unix(path) => serve_unix(app, &path, server_info.as_deref()).await,
        Listen::Tcp(addr) => serve_tcp(app, addr, server_info.as_deref()).await,
    }
}

async fn serve_tcp(
    app: Router,
    addr: std::net::SocketAddr,
    server_info: Option<&Path>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding to {addr} failed"))?;
    // Do not report `addr`: with port 0 the OS picks one.
    let bound = listener.local_addr()?;

    announce(&Listen::Tcp(bound), server_info)?;
    axum::serve(listener, app).await.context("HTTP server")?;
    Ok(())
}

async fn serve_unix(app: Router, path: &Path, server_info: Option<&Path>) -> Result<()> {
    // A socket survives a hard abort as a file and then blocks the next start.
    // Only remove it when there really is a socket there — otherwise a typo in
    // the path deletes a real file.
    if let Ok(meta) = std::fs::metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_socket() {
            std::fs::remove_file(path)
                .with_context(|| format!("removing stale socket: {}", path.display()))?;
        } else {
            anyhow::bail!(
                "{} exists and is not a socket — check the path",
                path.display()
            );
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating socket directory: {}", parent.display()))?;
    }

    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("binding to {} failed", path.display()))?;

    // The permissions are the access control here — so set them tightly, and do
    // it after binding (the file does not exist before).
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting permissions on {}", path.display()))?;

    announce(&Listen::Unix(path.to_path_buf()), server_info)?;
    axum::serve(listener, app).await.context("HTTP server")?;
    Ok(())
}

/// Tells the parent process where we listen.
///
/// Carries **no secret** — access now depends on the socket's file permissions or
/// on configured keys. The file stays useful when TCP is run with port 0.
fn announce(listen: &Listen, server_info: Option<&Path>) -> Result<()> {
    let info = ServerInfo {
        listen: listen.to_string(),
        pid: std::process::id(),
    };
    let encoded = serde_json::to_string(&info)?;

    if let Some(path) = server_info {
        std::fs::write(path, &encoded)
            .with_context(|| format!("writing server-info: {}", path.display()))?;
    }

    // Always to stdout as well, so a parent process can do without the file.
    // One line, flushed immediately — the caller is waiting for it.
    println!("{encoded}");
    use std::io::Write as _;
    std::io::stdout().flush()?;

    eprintln!("codex-api-wrapper serve: {listen}");
    Ok(())
}

// --- Handlers --------------------------------------------------------------

/// Readiness — can the daemon work?
///
/// `200` if yes, `503` if no. No key required, because a Kubernetes probe cannot
/// send one; the body therefore carries operational state only, no identity. Do
/// not expose.
///
/// Catches the case `/health` cannot see: `auth()` swallows refresh errors and
/// keeps reporting a valid sign-in while the refresh has long since failed for
/// good (DEPLOY.md §1).
async fn ready(State(state): State<AppState>) -> axum::response::Response {
    let status = auth::readiness(&state.manager, &state.auth_health).await;
    let code = if status.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(status)).into_response()
}

/// Liveness. Do not expose.
///
/// **Always** answers `200` while the process is alive — that is the point. Tie
/// liveness to the sign-in state and Kubernetes will kill the container in a
/// loop before anybody can exec in and sign in.
///
/// `authenticated` is a cached hint for the eye only. It deliberately neither
/// refreshes nor waits for the process-shared auth lock: a login may hold that
/// lock while waiting for a human, but liveness must keep answering. The
/// readiness probe is `/ready`'s job.
async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let authenticated = state
        .manager
        .auth_cached()
        .map(|auth| auth.is_chatgpt_auth())
        .unwrap_or(false);
    Json(json!({ "status": "ok", "authenticated": authenticated }))
}

/// `GET /metrics` — what this process has observed since it started.
///
/// Keyless, like `/health` and `/ready`, and for the same reason: it sits at the
/// root, which the path layout keeps off the reverse proxy. Whoever can reach it
/// is already inside. It carries no credential — only counters, latencies and
/// the last quota reading.
async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.metrics.snapshot())
}

/// Prometheus text exposition of the counters and quota observations used for analysis.
async fn prometheus_metrics(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.metrics.prometheus(),
    )
}

/// `GET /wire/v1/whoami` — who we are signed in as, straight from the token.
///
/// Needs no request to the backend. The `plan` here is the token's claim and
/// therefore fixed at issue time; the one in `/wire/v1/usage` is what the backend
/// reports now. The two can differ, and that is information, not a contradiction.
/// `GET /wire/v1/info` — which service, which build.
///
/// Answers without asking the backend and without touching the sign-in state:
/// a consumer must be able to find out what it is talking to even while the
/// daemon cannot work. `/ready` is the endpoint for the latter question.
///
/// Behind the API key like the rest of `/wire/v1`, though it carries nothing
/// secret — one rule per prefix is worth more than an exception.
async fn info(State(state): State<AppState>, headers: HeaderMap) -> axum::response::Response {
    if state.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    Json(ServiceInfo::current()).into_response()
}

async fn whoami(State(state): State<AppState>, headers: HeaderMap) -> axum::response::Response {
    if state.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    match auth::status(&state.manager).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &err.to_string(),
            "server_error",
            Some("internal_error"),
        ),
    }
}

#[derive(Deserialize)]
struct ModelsQuery {
    #[serde(default = "default_client_version")]
    client_version: String,
}

fn default_client_version() -> String {
    crate::DEFAULT_CLIENT_VERSION.to_string()
}

async fn models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ModelsQuery>,
) -> axum::response::Response {
    if state.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    let models = if query.client_version == crate::DEFAULT_CLIENT_VERSION {
        state.client.cached_models().map(|(_, models)| models)
    } else {
        state
            .client
            .models(&query.client_version)
            .await
            .map(Arc::new)
    };
    match models {
        // Projected, not passed through: the raw objects carry ~17 KB of
        // instruction template each, and the catalogue contradicts the backend's
        // own behaviour in three measured places. See `crate::models`.
        Ok(models) => Json(crate::models::catalogue(&models)).into_response(),
        Err(err) => upstream_error(&err),
    }
}

/// `GET /wire/v1/usage` — the account's quota, in the same shape a turn reports.
///
/// A request of its own, but the only source that answers "limit reached?" and
/// always carries **all** groups. A turn's event is free but sees the global
/// group only while it is the active one.
async fn usage(State(state): State<AppState>, headers: HeaderMap) -> axum::response::Response {
    if state.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    match state.client.usage().await {
        // Projected, not passed through: the same shape a turn's `rate_limits`
        // event carries, so a consumer never has to know which source an object
        // came from. See `crate::limits`.
        Ok(usage) => Json(crate::limits::UsageReport::from_usage(&usage)).into_response(),
        Err(err) => upstream_error(&err),
    }
}

/// `GET /v1/models` — OpenAI shape, and deliberately opinionated.
///
/// Hidden models are dropped, and a model carries **one** context length because
/// that is what an OpenAI client expects. Where the extra budget is worth
/// offering, it appears as a second entry (`gpt-6-sol:long`) — see
/// [`crate::models`]. `/wire/v1/models` carries both values for every model.
async fn openai_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> axum::response::Response {
    if state.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    match state.client.cached_models() {
        Ok((_, models)) => Json(crate::models::openai_list(&models)).into_response(),
        Err(err) => upstream_error(&err),
    }
}

/// One turn as SSE.
///
/// Every event is a JSON object in `data:`; the kind sits in the `type` field.
/// No `event:` field — otherwise the consumer would have to read two places.
///
/// If the client aborts the connection the stream is dropped and the upstream
/// request ends with it. That is why there is no `cancel` command.
async fn responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let Some(caller) = state.keys.authenticate(&headers) else {
        return unauthorized();
    };
    let decoded = match request_json::<StreamRequest>(&headers, body) {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    let DecodedJson {
        value: request,
        encoded_bytes,
        decoded_bytes,
        decode_ms,
        compressed,
    } = decoded;

    let model = request.model.clone();
    let connect_started = Instant::now();
    let stream = match state.client.stream(request).await {
        Ok(stream) => stream,
        // Errors *before* the first event come back as an HTTP status, not as an
        // SSE event: a status-200 stream containing nothing but an error event
        // would be harder for the caller to handle than a 400.
        Err(err) => {
            eprintln!("[{caller}] request rejected: {err}");
            state.metrics.record_rejected(SURFACE_WIRE, err.status);
            return upstream_error(&err);
        }
    };

    let mut recorder = state.metrics.start_turn(SURFACE_WIRE, &caller, &model);
    recorder.record_request(encoded_bytes, decoded_bytes, decode_ms, compressed);
    recorder.record_upstream_connect(connect_started.elapsed().as_secs_f64() * 1000.0);
    let sse = stream.map(move |event| {
        recorder.observe(&event);
        let payload = serde_json::to_string(&event)
            .unwrap_or_else(|err| format!(r#"{{"type":"failed","message":"{err}"}}"#));
        Ok::<_, std::convert::Infallible>(SseEvent::default().data(payload))
    });

    Sse::new(sse).keep_alive(sse_keep_alive()).into_response()
}

/// `POST /v1/chat/completions` — OpenAI shape, with streaming and non-streaming
/// responses.
///
/// Translation and response accumulation live in [`crate::openai_chat`].
async fn openai_chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let Some(caller) = state.keys.authenticate(&headers) else {
        return unauthorized();
    };
    let decoded = match request_json::<crate::openai_chat::ChatRequest>(&headers, body) {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    let DecodedJson {
        value: request,
        encoded_bytes,
        decoded_bytes,
        decode_ms,
        compressed,
    } = decoded;

    let include_usage = request
        .stream_options
        .as_ref()
        .is_some_and(|options| options.include_usage);
    let streaming = request.stream.unwrap_or(false);

    let wire = match crate::openai_chat::to_wire(&request) {
        Ok(wire) => wire,
        Err(message) => {
            return error(
                StatusCode::BAD_REQUEST,
                &message,
                "invalid_request_error",
                None,
            );
        }
    };

    let connect_started = Instant::now();
    let stream = match state.client.stream(wire).await {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("[{caller}] chat request rejected: {err}");
            state.metrics.record_rejected(SURFACE_CHAT, err.status);
            return upstream_error(&err);
        }
    };

    // Stable id for the whole turn; `created` stays 0 for the same reason as in
    // `models_response` — a moving timestamp would make caches differ.
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let model = request.model;
    let mut recorder = state.metrics.start_turn(SURFACE_CHAT, &caller, &model);
    recorder.record_request(encoded_bytes, decoded_bytes, decode_ms, compressed);
    recorder.record_upstream_connect(connect_started.elapsed().as_secs_f64() * 1000.0);

    if !streaming {
        let mut state = crate::openai_chat::ChatResponseState::default();
        let mut events = stream;
        while let Some(event) = events.next().await {
            recorder.observe(&event);
            state.apply(&event, &id, &model, false);
            if state.failed.is_some() {
                break;
            }
        }
        if let Some((message, retryable)) = state.failed {
            return upstream_chat_error(&message, retryable);
        }
        return Json(state.response(&id, &model)).into_response();
    }

    let mut state = crate::openai_chat::ChatResponseState::default();
    let sse = stream.flat_map(move |event| {
        recorder.observe(&event);
        let lines = state.apply(&event, &id, &model, include_usage);
        futures::stream::iter(
            lines
                .into_iter()
                .map(|line| Ok::<_, std::convert::Infallible>(SseEvent::default().data(line))),
        )
    });

    Sse::new(sse).keep_alive(sse_keep_alive()).into_response()
}

/// `POST /v1/responses` — the OpenAI Responses API, streaming and
/// non-streaming.
///
/// Translation and accumulation live in [`crate::openai_responses`]; why the
/// endpoint exists next to Chat Completions is documented there.
///
/// Unlike Chat Completions the stream carries `event:` names as well: that is
/// what OpenAI sends, and clients keying off it would otherwise see nothing. The
/// same information is in `data.type`, so a consumer reading only the payload
/// loses nothing. There is no `[DONE]` sentinel — `response.completed` is the
/// terminal event.
async fn openai_responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let Some(caller) = state.keys.authenticate(&headers) else {
        return unauthorized();
    };
    let decoded = match request_json::<crate::openai_responses::ResponsesRequest>(&headers, body) {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    let DecodedJson {
        value: request,
        encoded_bytes,
        decoded_bytes,
        decode_ms,
        compressed,
    } = decoded;

    let streaming = request.stream.unwrap_or(false);

    let wire = match crate::openai_responses::to_wire(&request) {
        Ok(wire) => wire,
        Err(message) => {
            return error(
                StatusCode::BAD_REQUEST,
                &message,
                "invalid_request_error",
                None,
            );
        }
    };

    let connect_started = Instant::now();
    let stream = match state.client.stream(wire).await {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("[{caller}] responses request rejected: {err}");
            state.metrics.record_rejected(SURFACE_RESPONSES, err.status);
            return upstream_error(&err);
        }
    };

    let id = format!("resp_{}", uuid::Uuid::new_v4().simple());
    let mut recorder = state
        .metrics
        .start_turn(SURFACE_RESPONSES, &caller, &request.model);
    recorder.record_request(encoded_bytes, decoded_bytes, decode_ms, compressed);
    recorder.record_upstream_connect(connect_started.elapsed().as_secs_f64() * 1000.0);
    let mut accumulator = crate::openai_responses::ResponsesState::new(id, &request);

    if !streaming {
        let mut events = stream;
        while let Some(event) = events.next().await {
            recorder.observe(&event);
            accumulator.apply(&event);
            if accumulator.failed.is_some() {
                break;
            }
        }
        if let Some((message, retryable)) = accumulator.failed {
            return upstream_chat_error(&message, retryable);
        }
        return Json(accumulator.response()).into_response();
    }

    let sse = stream.flat_map(move |event| {
        recorder.observe(&event);
        let events = accumulator.apply(&event);
        futures::stream::iter(events.into_iter().map(|(name, data)| {
            Ok::<_, std::convert::Infallible>(SseEvent::default().event(name).data(data))
        }))
    });

    Sse::new(sse).keep_alive(sse_keep_alive()).into_response()
}

fn upstream_chat_error(message: &str, retryable: bool) -> axum::response::Response {
    let status = if retryable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_GATEWAY
    };
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": "api_error",
                "code": "upstream_error"
            }
        })),
    )
        .into_response()
}

fn client_error(err: &crate::client::UpstreamError) -> serde_json::Value {
    if let Some(body) = &err.body
        && let Some(error) = body.get("error")
    {
        return error.clone();
    }
    json!({
        "message": err.message,
        "type": "api_error",
        "param": null,
        "code": "upstream_error",
    })
}

/// Passes the upstream's status through.
///
/// A 400 from the backend stays a 400, with its own wording. Only where there was
/// no answer at all (transport, auth) does it become a 502 — then the daemon
/// really is the broken link.
fn upstream_error(err: &crate::client::UpstreamError) -> axum::response::Response {
    let status = err
        .status
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    (
        status,
        Json(json!({
            "error": client_error(err),
            "upstream_status": err.status,
        })),
    )
        .into_response()
}

fn unauthorized() -> axum::response::Response {
    error(
        StatusCode::UNAUTHORIZED,
        "invalid or missing API key",
        "invalid_request_error",
        Some("invalid_api_key"),
    )
}

fn error(
    status: StatusCode,
    message: &str,
    error_type: &str,
    code: Option<&str>,
) -> axum::response::Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": error_type,
                "param": null,
                "code": code,
            }
        })),
    )
        .into_response()
}
