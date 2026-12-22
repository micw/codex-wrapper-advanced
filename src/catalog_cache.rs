//! Last known usable model catalogue for one account/plan and client version.
//! Cache only the fields consumed by `models.rs`, not the upstream payload.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

const REFRESH_RETRY_DELAY: Duration = Duration::from_secs(60);
const SCHEMA: u32 = 1;
const MAX_BYTES: usize = 512 * 1024;
const MAX_MODELS: usize = 512;
const MAX_SCOPE_BYTES: usize = 512;

pub(crate) struct CatalogCache {
    path: PathBuf,
    current: Arc<RwLock<Option<Snapshot>>>,
    // Serialize disk changes (including restore). The owned guard goes into the
    // blocking task so request cancellation cannot let a write be overtaken.
    disk: Arc<Mutex<()>>,
    refresh: Arc<Mutex<Option<Instant>>>,
}

struct Snapshot {
    account: String,
    version: String,
    models: Arc<Vec<Value>>,
    refreshed_at: Option<SystemTime>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredSnapshot {
    schema: u32,
    account: String,
    version: String,
    models: Vec<Value>,
    #[serde(default)]
    refreshed_at: Option<SystemTime>,
}

impl From<StoredSnapshot> for Snapshot {
    fn from(stored: StoredSnapshot) -> Self {
        Self {
            account: stored.account,
            version: stored.version,
            models: Arc::new(stored.models),
            refreshed_at: stored.refreshed_at,
        }
    }
}

impl CatalogCache {
    /// `path` is the snapshot file inside the configured, trusted persistent home.
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: Arc::default(),
            disk: Arc::default(),
            refresh: Arc::default(),
        }
    }

    /// Best-effort bootstrap. Missing, invalid, and unreadable files are cache
    /// misses. Never displace an already published in-memory snapshot.
    pub(crate) async fn restore(&self) {
        let disk = self.disk.clone().lock_owned().await;
        let current = self.current.clone();
        let path = self.path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _disk = disk;
            let empty = current.read().expect("catalogue lock").is_none();
            if empty && let Ok(snapshot) = read_snapshot(&path) {
                *current.write().expect("catalogue lock") = Some(snapshot.into());
            }
        })
        .await;
    }

    pub(crate) fn get(&self, account: &str, version: &str) -> Option<Arc<Vec<Value>>> {
        let current = self.current.read().expect("catalogue lock");
        let snapshot = current.as_ref()?;
        (snapshot.account == account && snapshot.version == version)
            .then(|| Arc::clone(&snapshot.models))
    }

    pub(crate) fn is_fresh(
        &self,
        account: &str,
        version: &str,
        now: SystemTime,
        max_age: Duration,
    ) -> bool {
        let current = self.current.read().expect("catalogue lock");
        current.as_ref().is_some_and(|snapshot| {
            snapshot.account == account
                && snapshot.version == version
                && snapshot
                    .refreshed_at
                    .and_then(|time| now.duration_since(time).ok())
                    .is_some_and(|age| age < max_age)
        })
    }

    /// Coalesce concurrent triggers and avoid retrying a failed request on every turn.
    pub(crate) fn try_refresh(&self, now: Instant) -> Option<OwnedMutexGuard<Option<Instant>>> {
        let mut guard = self.refresh.clone().try_lock_owned().ok()?;
        if guard.is_some_and(|last| now.saturating_duration_since(last) < REFRESH_RETRY_DELAY) {
            return None;
        }
        *guard = Some(now);
        Some(guard)
    }

    /// `account` is a non-secret account/plan scope, never an auth token.
    /// Invalid snapshots change neither memory nor disk. A storage error is
    /// returned to the caller but leaves the new valid snapshot in memory.
    pub(crate) async fn publish(
        &self,
        account: String,
        version: String,
        models: Vec<Value>,
    ) -> Result<()> {
        let disk = self.disk.clone().lock_owned().await;
        let current = self.current.clone();
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let _disk = disk;
            validate_scope(&account, &version)?;
            let snapshot = StoredSnapshot {
                schema: SCHEMA,
                account,
                version,
                models: project_models(models)?,
                refreshed_at: Some(SystemTime::now()),
            };
            let bytes = serde_json::to_vec(&snapshot).context("encode catalogue cache")?;
            ensure!(
                bytes.len() <= MAX_BYTES,
                "catalogue cache exceeds size limit"
            );
            *current.write().expect("catalogue lock") = Some(snapshot.into());
            write_snapshot(&path, &bytes).context("persist catalogue cache")
        })
        .await
        .context("catalogue cache worker failed")?
    }
}

fn validate_scope(account: &str, version: &str) -> Result<()> {
    for scope in [account, version] {
        ensure!(
            !scope.trim().is_empty() && scope.len() <= MAX_SCOPE_BYTES,
            "invalid catalogue cache scope"
        );
    }
    Ok(())
}

fn project_models(models: Vec<Value>) -> Result<Vec<Value>> {
    ensure!(
        !models.is_empty() && models.len() <= MAX_MODELS,
        "invalid catalogue model count"
    );
    let mut projected = Vec::with_capacity(models.len());
    for model in models {
        let Value::Object(mut fields) = model else {
            anyhow::bail!("invalid catalogue model object");
        };
        ensure!(
            fields
                .get("slug")
                .and_then(Value::as_str)
                .is_some_and(|slug| {
                    !slug.is_empty() && !slug.chars().any(|c| c.is_whitespace() || c.is_control())
                }),
            "invalid catalogue model slug"
        );
        let modalities = fields.remove("input_modalities");
        let levels = fields.remove("supported_reasoning_levels");
        let tiers = fields.remove("service_tiers");
        // Match models.rs' typed reads and its treatment of optional fields.
        fields.retain(|key, value| match key.as_str() {
            "slug"
            | "display_name"
            | "description"
            | "visibility"
            | "default_reasoning_level"
            | "default_service_tier" => value.is_string(),
            "context_window" | "max_context_window" => value.as_i64().is_some(),
            "supports_reasoning_summary_parameter" => value.is_boolean(),
            _ => false,
        });
        if let Some(Value::Array(modalities)) = modalities {
            let supported = modalities
                .into_iter()
                .filter(|m| matches!(m.as_str(), Some("text" | "image")))
                .collect();
            fields.insert("input_modalities".into(), Value::Array(supported));
        }
        if let Some(Value::Array(levels)) = levels {
            let efforts = levels
                .iter()
                .filter_map(|level| level.get("effort").and_then(Value::as_str))
                .map(|effort| json!({"effort": effort}))
                .collect();
            fields.insert("supported_reasoning_levels".into(), Value::Array(efforts));
        }
        if let Some(Value::Array(tiers)) = tiers
            && let Some(tier) = tiers.iter().find(|t| t["id"].as_str() == Some("priority"))
        {
            let mut priority = json!({"id": "priority"});
            if let Some(description) = tier["description"].as_str() {
                priority["description"] = json!(description);
            }
            fields.insert("service_tiers".into(), json!([priority]));
        }
        projected.push(Value::Object(fields));
    }
    let mut slugs = HashSet::new();
    ensure!(
        projected
            .iter()
            .all(|model| slugs.insert(model["slug"].as_str().expect("validated slug"))),
        "duplicate catalogue model slug"
    );
    Ok(projected)
}

#[cfg(unix)]
fn read_snapshot(path: &Path) -> Result<StoredSnapshot> {
    use std::fs::{File, symlink_metadata};
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    let valid_file = |metadata: &std::fs::Metadata| {
        metadata.is_file()
            && metadata.permissions().mode() & 0o077 == 0
            && metadata.len() <= MAX_BYTES as u64
    };
    // Refuse symlinks, non-regular files (e.g. FIFOs), and non-private snapshots.
    ensure!(valid_file(&symlink_metadata(path)?), "invalid cache file");
    let file = File::open(path)?;
    ensure!(valid_file(&file.metadata()?), "invalid cache file");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BYTES,
        "catalogue cache exceeds size limit"
    );
    let mut snapshot: StoredSnapshot = serde_json::from_slice(&bytes)?;
    ensure!(
        snapshot.schema == SCHEMA,
        "unsupported catalogue cache schema"
    );
    validate_scope(&snapshot.account, &snapshot.version)?;
    snapshot.models = project_models(snapshot.models)?;
    Ok(snapshot)
}

#[cfg(unix)]
fn write_snapshot(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    ensure!(
        path.file_name().is_some(),
        "missing catalogue cache filename"
    );
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let temp = parent.join(format!(".catalog-cache-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

// There is no portable std API for creating a private file on other platforms.
#[cfg(not(unix))]
fn read_snapshot(_path: &Path) -> Result<StoredSnapshot> {
    anyhow::bail!("private catalogue cache storage is unsupported on this platform")
}

#[cfg(not(unix))]
fn write_snapshot(_path: &Path, _bytes: &[u8]) -> Result<()> {
    anyhow::bail!("private catalogue cache storage is unsupported on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;

            let path = std::env::temp_dir().join(format!("catalog-cache-{}", uuid::Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }

        fn snapshot(&self) -> PathBuf {
            self.0.join("catalogue.json")
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn restore_preserves_projection_and_matches_both_scope_keys() {
        let home = TempHome::new();
        let path = home.snapshot();
        let cache = CatalogCache::new(path.clone());
        let raw = vec![json!({
            "slug": "gpt-6.2-sol", "display_name": "Sol", "visibility": "list",
            "description": "Test model", "context_window": 500_000, "max_context_window": 872_000,
            "input_modalities": ["text", "audio", "image"], "default_reasoning_level": "low",
            "supports_reasoning_summary_parameter": false,
            "supported_reasoning_levels": [{"effort": "low", "unused": "private-level"}],
            "default_service_tier": "priority", "service_tiers": [
                {"id": "flex", "description": "private-tier"},
                {"id": "priority", "description": "Fast tier", "unused": "private-extra"}
            ],
            "instructions_template": "private-template"
        })];
        cache
            .publish("account-pro".into(), "1.2.3".into(), raw.clone())
            .await
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        assert!(!fs::read_to_string(&path).unwrap().contains("private-"));
        assert_eq!(fs::read_dir(&home.0).unwrap().count(), 1);

        let restored = CatalogCache::new(path);
        restored.restore().await;
        let models = restored.get("account-pro", "1.2.3").unwrap();
        assert_eq!(cache.get("account-pro", "1.2.3").unwrap(), models);
        assert!(restored.get("another-pro", "1.2.3").is_none());
        assert!(restored.get("account-plus", "1.2.3").is_none());
        assert!(restored.get("account-pro", "1.2.4").is_none());
        assert_eq!(
            crate::models::catalogue(&models),
            crate::models::catalogue(&raw)
        );
        assert_eq!(
            crate::models::openai_list(&models),
            crate::models::openai_list(&raw)
        );

        restored
            .publish("another-plus".into(), "1.2.4".into(), raw)
            .await
            .unwrap();
        assert!(restored.get("account-pro", "1.2.3").is_none());
        let reopened = CatalogCache::new(home.snapshot());
        reopened.restore().await;
        assert!(reopened.get("account-pro", "1.2.3").is_none());
        assert!(reopened.get("another-plus", "1.2.4").is_some());
    }

    #[tokio::test]
    async fn invalid_publish_never_replaces_previous_snapshot() {
        let home = TempHome::new();
        let path = home.snapshot();
        let cache = CatalogCache::new(path.clone());
        let previous = vec![json!({"slug": "previous"})];
        cache
            .publish("account".into(), "1.2.3".into(), previous.clone())
            .await
            .unwrap();
        let original = fs::read(&path).unwrap();
        for invalid in [
            vec![],
            vec![json!("bad-model")],
            vec![json!({"slug": " "})],
            vec![json!({"slug": "same"}), json!({"slug": "same"})],
            vec![json!({"slug": "new", "description": "x".repeat(MAX_BYTES)})],
        ] {
            assert!(
                cache
                    .publish("account".into(), "1.2.3".into(), invalid)
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), original);
            assert_eq!(*cache.get("account", "1.2.3").unwrap(), previous);
        }
    }

    #[tokio::test]
    async fn invalid_previous_file_is_ignored_and_can_be_replaced() {
        let home = TempHome::new();
        let path = home.snapshot();
        let malformed = |schema, models| {
            serde_json::to_vec(&json!({
                "schema": schema, "account": "account", "version": "1.2.3", "models": models
            }))
            .unwrap()
        };
        for bytes in [
            b"truncated{".to_vec(),
            malformed(SCHEMA + 1, json!([{"slug": "other-schema"}])),
            malformed(SCHEMA, json!([{}])),
            vec![b' '; MAX_BYTES + 1],
        ] {
            write_snapshot(&path, &bytes).unwrap();
            let cache = CatalogCache::new(path.clone());
            cache.restore().await;
            assert!(cache.get("account", "1.2.3").is_none());
        }
        let cache = CatalogCache::new(path.clone());
        cache
            .publish(
                "account".into(),
                "1.2.3".into(),
                vec![json!({"slug": "recovered"})],
            )
            .await
            .unwrap();
        let reopened = CatalogCache::new(path);
        reopened.restore().await;
        assert_eq!(
            reopened.get("account", "1.2.3").unwrap()[0]["slug"],
            "recovered"
        );
    }

    #[tokio::test]
    async fn refresh_age_survives_restart_and_legacy_snapshots_stay_usable() {
        let home = TempHome::new();
        let path = home.snapshot();
        let version = "1.2.3";
        let max_age = Duration::from_secs(4 * 60 * 60);
        write_snapshot(
            &path,
            &serde_json::to_vec(&json!({
                "schema": SCHEMA, "account": "account", "version": version,
                "models": [{"slug": "legacy"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let cache = CatalogCache::new(path.clone());
        cache.restore().await;
        assert!(cache.get("account", version).is_some());
        assert!(!cache.is_fresh("account", version, SystemTime::now(), max_age));
        cache
            .publish(
                "account".into(),
                version.into(),
                vec![json!({"slug":"new"})],
            )
            .await
            .unwrap();
        let reopened = CatalogCache::new(path);
        reopened.restore().await;
        let refreshed = reopened
            .current
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .refreshed_at
            .unwrap();
        assert!(reopened.is_fresh(
            "account",
            version,
            refreshed + max_age - Duration::from_secs(1),
            max_age
        ));
        assert!(!reopened.is_fresh("account", version, refreshed + max_age, max_age));
        assert!(!reopened.is_fresh("other-account", version, refreshed, max_age));
        assert!(!reopened.is_fresh("account", "other-version", refreshed, max_age));
        assert!(reopened.get("account", version).is_some());
    }

    #[test]
    fn refresh_is_single_flight_and_repeated_failures_are_throttled() {
        let home = TempHome::new();
        let cache = CatalogCache::new(home.snapshot());
        let now = Instant::now();
        let permit = cache.try_refresh(now).unwrap();
        assert!(cache.try_refresh(now + REFRESH_RETRY_DELAY).is_none());
        drop(permit);
        assert!(cache.try_refresh(now).is_none());
        assert!(cache.try_refresh(now + REFRESH_RETRY_DELAY).is_some());
    }

    #[tokio::test]
    async fn storage_failure_does_not_discard_live_snapshot() {
        let home = TempHome::new();
        let path = home.snapshot();
        write_snapshot(&path, b"not a parent directory").unwrap();
        let cache = CatalogCache::new(path.join("catalogue.json"));
        let models = vec![json!({"slug": "live"})];
        assert!(
            cache
                .publish("account".into(), "1.2.3".into(), models.clone())
                .await
                .is_err()
        );
        cache.restore().await;
        assert_eq!(*cache.get("account", "1.2.3").unwrap(), models);
    }
}
