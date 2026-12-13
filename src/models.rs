//! The model catalogue, projected.
//!
//! **Not a pass-through.** The backend objects carry an `instructions_template`
//! of ~17 KB each — 169 KB for a list that usually fills a picker — and the
//! catalogue disagrees with the backend's own behaviour in three measured places
//! (MESSUNGEN.md §14 and §16). Neither belongs in a consumer's contract.
//!
//! Two shapes come out of here:
//!
//! * [`catalogue`] for `/wire/v1/models` — **complete**, every model with a
//!   `hidden` flag, both context values, the corrected reasoning levels.
//! * [`openai_list`] for `/v1/models` — **opinionated**: hidden models dropped,
//!   one context length per entry, and a `:long` variant where the extra budget
//!   is worth offering.
//!
//! # Corrections are a ceiling, never a lift
//!
//! Where a measurement contradicts the catalogue, it may only **cap** the
//! published value. Raising one would promise something the backend does not,
//! and today's measurement is tomorrow's lie. Everything measured is dated in
//! MESSUNGEN.md; only the cap lives here.

use serde_json::Value;
use serde_json::json;

/// Codex agent modes that the wrapper cannot provide. Ultra uses automatic task
/// delegation; Persistent relies on the Codex runtime to keep working across turns.
fn is_projected_reasoning_level(level: &str) -> bool {
    !matches!(level, "ultra" | "persistent")
}

const NONE: &str = "none";

/// Don't extend the legacy synthetic `none` choice to these models. An explicit
/// catalogue declaration always takes precedence over this compatibility rule.
const NO_SYNTHETIC_NONE: &[&str] = &[
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-5.3-codex-spark",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.3-astra",
];

/// Caps on `max_context_window` where the catalogue over-promises.
///
/// Measured 2026-08-28 (MESSUNGEN.md §16): `gpt-5.4` declares 1 000 000 and
/// refuses ~950 000. 872 000 is the value the rest of the same tier declares and
/// that four models accepted verbatim (871 963 tokens through on terra, luna,
/// gpt-reserve and codex-auto-review), so it caps without inventing a number.
///
/// Only ever lowers. A model missing here keeps its catalogue value.
const MAX_CONTEXT_CAPS: &[(&str, i64)] = &[("gpt-5.4", 872_000)];

/// Models that get a second `/v1/models` entry for the larger budget.
///
/// A variant doubles a picker entry for **no functional difference** — both ids
/// produce byte-identical requests, since the daemon sends no context field.
/// Selected Sol models get variants; for everything else `/wire/v1/models`
/// carries `max_context_length` and a consumer can budget it itself.
/// `gpt-6.1-sol` accepted 872,060 input tokens on 2026-10-06; the published
/// 872,000-token budget stays at the catalogue's declared ceiling.
/// GPT-6.2 Sol uses the official 0.169.1 catalogue's 500,000/872,000 budgets,
/// not a new live long-context measurement.
const LONG_VARIANTS: &[&str] = &["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-sol", "gpt-5.6-sol"];

/// Separator between model and variant. Matches the house convention on the
/// Claude side (`opus:high`).
const VARIANT_SEPARATOR: char = ':';

/// The suffix that selects the larger budget.
const LONG_SUFFIX: &str = "long";

/// Strips a variant suffix, yielding the name the backend knows.
///
/// `gpt-6-sol:long` and `gpt-6-sol` are the same model — the variant only
/// says which context budget the caller intends to keep to.
pub fn wire_model(id: &str) -> &str {
    id.split_once(VARIANT_SEPARATOR)
        .map_or(id, |(model, _variant)| model)
}

/// `GET /wire/v1/models` — every model, with wrapper-supported capabilities.
pub fn catalogue(models: &[Value]) -> Value {
    let mut entries = Vec::new();
    for model in models {
        let base = entry(model);
        let mut advertised = base.clone();
        if let Some(options) = model_options(model) {
            advertised["model_options"] = options;
        }
        entries.push(advertised);
        // Older variants are synthesized by existing consumers. Publish only the
        // newly requested Sol variant explicitly so they can discover it now.
        if base["id"] == "gpt-6.2-sol"
            && let Some(max) = long_variant(model)
        {
            let mut long = base;
            long["id"] = json!(format!("gpt-6.2-sol{VARIANT_SEPARATOR}{LONG_SUFFIX}"));
            long["default_context_length"] = json!(max);
            long["max_context_length"] = json!(max);
            let name = model
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or("gpt-6.2-sol");
            long["display_name"] = json!(format!("{name} (Long context)"));
            entries.push(long);
        }
    }
    json!({ "models": entries })
}

fn entry(model: &Value) -> Value {
    let slug = model
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "id": slug,
        "model": slug,
        "display_name": model.get("display_name").and_then(Value::as_str),
        "description": model.get("description").and_then(Value::as_str),
        "hidden": model.get("visibility").and_then(Value::as_str) != Some("list"),
        "input_modalities": input_modalities(model),
        "default_context_length": context_default(model),
        "max_context_length": context_max(model),
        "reasoning": {
            "levels": reasoning_levels(model),
            "default": model.get("default_reasoning_level").and_then(Value::as_str)
                .filter(|level| is_projected_reasoning_level(level)),
            // Absent means supported: only the one model that cannot says so.
            "summary_supported": model
                .get("supports_reasoning_summary_parameter")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        },
    })
}

const PRIORITY: &str = "priority";

/// The SDK only sends a service tier actually supported by the model.
fn priority_tier(model: &Value) -> Option<&Value> {
    model
        .get("service_tiers")?
        .as_array()?
        .iter()
        .find(|tier| tier.get("id").and_then(Value::as_str) == Some(PRIORITY))
}

fn long_context(model: &Value) -> Option<i64> {
    let (default, max) = (context_default(model)?, context_max(model)?);
    (default > 0 && max > default).then_some(max)
}

fn model_options(model: &Value) -> Option<Value> {
    let mut options = Vec::new();
    if let Some(tier) = priority_tier(model) {
        let default = if model.get("default_service_tier").and_then(Value::as_str) == Some(PRIORITY)
        {
            "fast"
        } else {
            "standard"
        };
        let mut fast = json!({"id": "fast", "name": "Fast"});
        if let Some(description) = tier
            .get("description")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            fast["description"] = json!(description);
        }
        options.push(
            json!({"id": "speed", "name": "Speed", "default_value": default,
            "values": [{"id": "standard", "name": "Standard"}, fast]}),
        );
    }
    if long_context(model).is_some() {
        options.push(
            json!({"id": "context", "name": "Context", "default_value": "standard",
            "values": [{"id": "standard", "name": "Standard"}, {"id": "long", "name": "Long"}]}),
        );
    }
    (!options.is_empty()).then_some(json!(options))
}

/// Typed wrapper interpretation of generic Wire choices. No caller-controlled
/// tier string is ever copied into the upstream request.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelSelections {
    fast: bool,
    long: bool,
}

impl ModelSelections {
    pub fn parse(
        options: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self, &'static str> {
        let mut selected = Self::default();
        for (key, value) in options {
            match (key.as_str(), value.as_str()) {
                ("speed" | "context", "standard") => {}
                ("speed", "fast") => selected.fast = true,
                ("context", "long") => selected.long = true,
                ("speed", _) => {
                    return Err("Invalid model_options.speed; expected standard or fast");
                }
                ("context", _) => {
                    return Err("Invalid model_options.context; expected standard or long");
                }
                _ => return Err("Unknown model_options key"),
            }
        }
        Ok(selected)
    }

    pub fn needs_catalogue(&self) -> bool {
        self.fast || self.long
    }

    pub fn validate(&self, slug: &str, models: &[Value]) -> Result<(), &'static str> {
        let model = models
            .iter()
            .find(|m| m.get("slug").and_then(Value::as_str) == Some(slug))
            .ok_or("Model is not in the upstream catalogue for model_options validation")?;
        if self.fast && priority_tier(model).is_none() {
            return Err("Fast speed is not supported for this model");
        }
        if self.long && long_context(model).is_none() {
            return Err("Long context is not supported for this model");
        }
        Ok(())
    }

    pub fn service_tier(&self) -> Option<&'static str> {
        self.fast.then_some(PRIORITY)
    }
}

#[cfg(test)]
mod model_option_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn wire_options_respect_catalogue_defaults_and_leave_alias_unchanged() {
        let mut sol = json!({"slug":"gpt-6.2-sol", "context_window":500_000,
            "max_context_window":872_000, "visibility":"list",
            "service_tiers":[{"id":"priority", "description":"2x speed, increased usage"}]});
        assert_eq!(
            catalogue(&[sol.clone()])["models"][0]["model_options"][0]["default_value"],
            "standard"
        );
        sol["default_service_tier"] = json!("priority");
        let projected = catalogue(&[sol.clone()]);
        assert_eq!(
            projected["models"][0]["model_options"],
            json!([
                {"id":"speed", "name":"Speed", "default_value":"fast", "values":[
                    {"id":"standard", "name":"Standard"},
                    {"id":"fast", "name":"Fast", "description":"2x speed, increased usage"}]},
                {"id":"context", "name":"Context", "default_value":"standard", "values":[
                    {"id":"standard", "name":"Standard"}, {"id":"long", "name":"Long"}]}
            ])
        );
        assert_eq!(projected["models"][1]["id"], "gpt-6.2-sol:long");
        assert!(projected["models"][1].get("model_options").is_none());
        assert!(
            openai_list(&[sol])["data"][0]
                .get("model_options")
                .is_none()
        );
    }

    #[test]
    fn wire_option_validation_rejects_unknown_and_unavailable_choices() {
        let selectable = json!({"slug":"selectable", "context_window":100,
            "max_context_window":200, "service_tiers":[{"id":"priority"}]});
        let unavailable = json!({"slug":"unavailable", "context_window":200, "max_context_window":200,
            "default_service_tier":"priority", "additional_speed_tiers":["fast"],
            "service_tiers":[{"id":"flex"}]});
        assert!(
            catalogue(std::slice::from_ref(&unavailable))["models"][0]
                .get("model_options")
                .is_none()
        );
        let models = [selectable, unavailable];
        let selections = |key: &str, value: &str| {
            ModelSelections::parse(&BTreeMap::from([(key.into(), value.into())]))
        };
        for (key, value) in [("speed", "fast"), ("context", "long")] {
            let selection = selections(key, value).unwrap();
            assert!(selection.needs_catalogue());
            assert!(selection.validate("selectable", &models).is_ok());
            assert!(selection.validate("unavailable", &models).is_err());
            assert!(selection.validate("unknown", &models).is_err());
        }
        assert!(!selections("speed", "standard").unwrap().needs_catalogue());
        for (key, value) in [
            ("tier", "priority"),
            ("speed", "priority"),
            ("context", "large"),
        ] {
            assert!(selections(key, value).is_err());
        }
    }
}

/// Advertise only declared modalities supported by the wrapper's input contract.
///
/// Raw wire/Responses items can pass through other types; that does not promise
/// wrapper support for audio or future backend modalities.
fn input_modalities(model: &Value) -> Vec<&str> {
    model
        .get("input_modalities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|modality| matches!(*modality, "text" | "image"))
        .collect()
}

/// What Codex itself runs with.
pub fn context_default(model: &Value) -> Option<i64> {
    model.get("context_window").and_then(Value::as_i64)
}

/// The usable ceiling: the catalogue's, capped where it over-promises.
pub fn context_max(model: &Value) -> Option<i64> {
    let slug = model
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let declared = model
        .get("max_context_window")
        .and_then(Value::as_i64)
        .or_else(|| context_default(model))?;
    let cap = MAX_CONTEXT_CAPS
        .iter()
        .find(|(name, _)| *name == slug)
        .map(|(_, cap)| *cap);
    Some(cap.map_or(declared, |cap| declared.min(cap)))
}

/// The corrected level list — see the constants for what moves and why.
pub fn reasoning_levels(model: &Value) -> Vec<&str> {
    let slug = model
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut supported: Vec<_> = model
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("effort").and_then(Value::as_str))
        .filter(|level| is_projected_reasoning_level(level))
        .collect();
    // Never invent a choice for a model with no supported levels. Preserve the
    // backend's order and avoid duplicating `none` if it is already declared.
    if !supported.is_empty() && !NO_SYNTHETIC_NONE.contains(&slug) && !supported.contains(&NONE) {
        supported.insert(0, NONE);
    }
    supported
}

/// Does this model get a `:long` entry, and is there anything to gain?
fn long_variant(model: &Value) -> Option<i64> {
    let slug = model.get("slug").and_then(Value::as_str)?;
    if !LONG_VARIANTS.contains(&slug) {
        return None;
    }
    let (default, max) = (context_default(model)?, context_max(model)?);
    (max > default).then_some(max)
}

/// `GET /v1/models` — hidden models dropped, one context length per entry.
pub fn openai_list(models: &[Value]) -> Value {
    let mut data = Vec::new();
    for model in models
        .iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) == Some("list"))
    {
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        data.push(openai_entry(model, slug, context_default(model)));
        if let Some(max) = long_variant(model) {
            let id = format!("{slug}{VARIANT_SEPARATOR}{LONG_SUFFIX}");
            data.push(openai_entry(model, &id, Some(max)));
        }
    }
    json!({ "object": "list", "data": data })
}

fn openai_entry(model: &Value, id: &str, context_length: Option<i64>) -> Value {
    let mut object = json!({
        "id": id,
        "object": "model",
        // The backend names no date, and a moving `now()` would be worse than an
        // honestly wrong constant — it would make every response differ.
        "created": 0,
        "owned_by": "openai",
    });
    let map = object.as_object_mut().expect("object");
    if let Some(name) = model.get("display_name").and_then(Value::as_str) {
        map.insert("display_name".to_string(), json!(name));
    }
    if let Some(length) = context_length {
        map.insert("context_length".to_string(), json!(length));
    }
    let levels = reasoning_levels(model);
    if !levels.is_empty() {
        map.insert("reasoning_levels".to_string(), json!(levels));
    }
    object
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real catalogue, verbatim except for the ~17 KB instruction templates,
    /// which are stubbed to a marker so the projection can be shown to drop them.
    const CATALOGUE: &str = include_str!("../fixtures/models.json");

    fn models() -> Vec<Value> {
        serde_json::from_str(CATALOGUE).expect("fixture")
    }

    fn find<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
        list.as_array()?.iter().find(|entry| entry["id"] == id)
    }

    #[test]
    fn the_catalogue_keeps_every_model_and_flags_the_hidden_ones() {
        let wire = catalogue(&models());
        let list = &wire["models"];

        assert_eq!(list.as_array().map(Vec::len), Some(9));
        assert_eq!(find(list, "gpt-6-sol").unwrap()["hidden"], false);
        assert_eq!(find(list, "gpt-reserve").unwrap()["hidden"], true);
        assert_eq!(find(list, "codex-auto-review").unwrap()["hidden"], true);
    }

    /// The reason the projection exists: 169 KB of instruction templates for a
    /// list that fills a picker.
    #[test]
    fn the_catalogue_drops_the_instruction_templates() {
        let wire = serde_json::to_string(&catalogue(&models())).unwrap();
        assert!(!wire.contains("instructions_template"));
        assert!(wire.len() < 8_000, "was {} bytes", wire.len());
    }

    #[test]
    fn both_context_values_are_reported() {
        let wire = catalogue(&models());
        let sol = find(&wire["models"], "gpt-6-sol").unwrap();

        assert_eq!(sol["default_context_length"], 272_000);
        assert_eq!(sol["max_context_length"], 872_000);
        // No derived threshold: when to compact is the consumer's policy, and
        // Codex' 90 % rule is Codex' business. The two numbers above suffice.
        assert!(sol.get("compact_at").is_none());
    }

    /// The one correction. `gpt-5.4` declares a million and refuses ~950 000.
    #[test]
    fn an_over_promised_maximum_is_capped() {
        let mut five_four = models()[0].clone();
        five_four["slug"] = json!("gpt-5.4");
        five_four["max_context_window"] = json!(1_000_000);

        assert_eq!(context_max(&five_four), Some(872_000));
        let wire = catalogue(&models());
        // Everyone else keeps the catalogue's word.
        assert_eq!(
            find(&wire["models"], "gpt-5.6-terra").unwrap()["max_context_length"],
            872_000
        );
        assert_eq!(
            find(&wire["models"], "gpt-5.5").unwrap()["max_context_length"],
            272_000
        );
    }

    /// A correction may only lower. Raising one would promise what the backend
    /// does not, and a measurement ages worse than a declaration.
    #[test]
    fn a_cap_never_raises() {
        for model in models() {
            let declared = model["max_context_window"].as_i64();
            let served = context_max(&model);
            if let (Some(declared), Some(served)) = (declared, served) {
                assert!(served <= declared, "{} was raised", model["slug"]);
            }
        }
    }

    #[test]
    fn reasoning_levels_match_what_the_api_accepts() {
        let list = models();
        let astra = list.iter().find(|m| m["slug"] == "gpt-6-astra").unwrap();
        let sol = list.iter().find(|m| m["slug"] == "gpt-6-sol").unwrap();
        let luna = list.iter().find(|m| m["slug"] == "gpt-6-luna").unwrap();
        let old_sol = list.iter().find(|m| m["slug"] == "gpt-5.6-sol").unwrap();

        assert_eq!(
            reasoning_levels(astra),
            ["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            reasoning_levels(sol),
            ["none", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            reasoning_levels(luna),
            ["none", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            reasoning_levels(old_sol),
            ["none", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn six_two_catalogue_preserves_declared_capabilities_without_inventing_none() {
        // Sol's live catalogue adds audio to the bundled rust-v0.169.1 metadata.
        // Astra remains text/image. No subscription calls are needed.
        for (slug, context, modalities) in [
            ("gpt-6.2-sol", 500_000, json!(["text", "image", "audio"])),
            ("gpt-6.2-astra", 272_000, json!(["text", "image"])),
        ] {
            let model = json!({
                "slug": slug, "visibility": "list",
                "input_modalities": modalities,
                "context_window": context, "max_context_window": 872_000,
                "default_reasoning_level": "low",
                "supports_reasoning_summary_parameter": true,
                "supported_reasoning_levels": [
                    {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                    {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"}
                ]
            });
            let projected = catalogue(std::slice::from_ref(&model));
            let entry = &projected["models"][0];
            assert_eq!(entry["default_context_length"], context);
            assert_eq!(entry["max_context_length"], 872_000);
            assert_eq!(
                entry["reasoning"]["levels"],
                json!(["low", "medium", "high", "xhigh", "max"])
            );
            assert_eq!(entry["reasoning"]["default"], "low");
            assert_eq!(entry["input_modalities"], json!(["text", "image"]));
            let expected_count = if slug == "gpt-6.2-sol" { 2 } else { 1 };
            assert_eq!(
                projected["models"].as_array().unwrap().len(),
                expected_count
            );
            assert_eq!(entry["id"], slug);
            if slug == "gpt-6.2-sol" {
                let long = find(&projected["models"], "gpt-6.2-sol:long").unwrap();
                assert_eq!(long["model"], slug);
                assert_eq!(long["default_context_length"], 872_000);
                assert_eq!(long["max_context_length"], 872_000);
                assert_eq!(long["display_name"], "gpt-6.2-sol (Long context)");
                for field in ["hidden", "input_modalities", "reasoning"] {
                    assert_eq!(long[field], entry[field]);
                }
            }
            let list = openai_list(&[model]);
            assert_eq!(list["data"].as_array().unwrap().len(), expected_count);
            assert_eq!(list["data"][0]["id"], slug);
            assert_eq!(list["data"][0]["context_length"], context);
            if slug == "gpt-6.2-sol" {
                let long = find(&list["data"], "gpt-6.2-sol:long").unwrap();
                assert_eq!(long["context_length"], 872_000);
                assert_eq!(
                    long["reasoning_levels"],
                    list["data"][0]["reasoning_levels"]
                );
                assert_eq!(wire_model("gpt-6.2-sol:long"), wire_model(slug));
            }
            assert_eq!(wire_model(slug), slug);
        }
    }

    #[test]
    fn six_three_astra_projects_catalogue_defaults_and_generic_long() {
        // Minimal upstream-shaped fixtures reproducing the two observed defaults;
        // fields unrelated to the projection (including prompts) are omitted.
        for (fixture, default) in [
            (
                include_str!("../fixtures/models-01774-astra-medium.json"),
                "medium",
            ),
            (
                include_str!("../fixtures/models-01774-astra-low.json"),
                "low",
            ),
        ] {
            let models: Vec<Value> = serde_json::from_str(fixture).unwrap();
            let wire = catalogue(&models);
            let list = openai_list(&models);
            let slug = "gpt-6.3-astra";
            let entry = find(&wire["models"], slug).unwrap();
            let levels = json!(["low", "medium", "high", "xhigh", "max"]);
            assert_eq!(entry["model"], slug);
            assert_eq!(entry["hidden"], false);
            assert_eq!(entry["default_context_length"], 272_000);
            assert_eq!(entry["max_context_length"], 872_000);
            assert_eq!(entry["input_modalities"], json!(["text", "image"]));
            assert_eq!(entry["reasoning"]["levels"], levels);
            assert_eq!(entry["reasoning"]["default"], default);
            assert_eq!(
                entry["model_options"],
                json!([
                    {"id":"speed", "name":"Speed", "default_value":"standard", "values":[
                        {"id":"standard", "name":"Standard"},
                        {"id":"fast", "name":"Fast", "description":"2x speed, increased usage"}]},
                    {"id":"context", "name":"Context", "default_value":"standard", "values":[
                        {"id":"standard", "name":"Standard"}, {"id":"long", "name":"Long"}]}
                ])
            );
            let selections = ModelSelections::parse(&std::collections::BTreeMap::from([
                ("context".into(), "long".into()),
                ("speed".into(), "fast".into()),
            ]))
            .unwrap();
            assert!(selections.validate(slug, &models).is_ok());
            assert_eq!(selections.service_tier(), Some("priority"));

            let openai = find(&list["data"], slug).unwrap();
            assert_eq!(openai["context_length"], 272_000);
            assert_eq!(openai["reasoning_levels"], levels);
            assert!(find(&wire["models"], "gpt-6.3-astra:long").is_none());
            assert!(find(&list["data"], "gpt-6.3-astra:long").is_none());
        }
    }

    #[test]
    fn six_three_astra_does_not_invent_headroom() {
        let models = [json!({"slug":"gpt-6.3-astra", "context_window":272_000})];
        let wire = catalogue(&models);
        let entry = &wire["models"][0];
        assert_eq!(entry["max_context_length"], 272_000);
        assert!(entry.get("model_options").is_none());
        let selection = ModelSelections::parse(&std::collections::BTreeMap::from([(
            "context".into(),
            "long".into(),
        )]))
        .unwrap();
        assert!(selection.validate("gpt-6.3-astra", &models).is_err());
    }

    #[test]
    fn reasoning_projection_preserves_explicit_none_and_drops_runtime_modes() {
        for slug in ["gpt-6.3-astra", "gpt-6-sol"] {
            for runtime_only in ["ultra", "persistent"] {
                let mut model = json!({
                    "slug": slug,
                    "supported_reasoning_levels": [{"effort": runtime_only}],
                    "default_reasoning_level": runtime_only,
                });
                let projected = &catalogue(std::slice::from_ref(&model))["models"][0];
                assert_eq!(projected["reasoning"]["levels"], json!([]));
                assert_eq!(projected["reasoning"]["default"], Value::Null);

                model["supported_reasoning_levels"] = json!([
                    {"effort": "low"}, {"effort": "none"}, {"effort": runtime_only},
                ]);
                assert_eq!(reasoning_levels(&model), ["low", "none"]);
            }
        }
    }

    #[test]
    fn explicit_wire_long_uses_declared_budget_and_preserves_visibility() {
        let model = json!({
            "slug": "gpt-6.2-sol", "display_name": "Sol", "visibility": "hide",
            "context_window": 400_000, "max_context_window": 700_000,
            "input_modalities": ["image", "audio"]
        });
        let wire = catalogue(&[model]);
        let long = find(&wire["models"], "gpt-6.2-sol:long").unwrap();
        assert_eq!(long["default_context_length"], 700_000);
        assert_eq!(long["max_context_length"], 700_000);
        assert_eq!(long["model"], "gpt-6.2-sol");
        assert_eq!(long["hidden"], true);
        assert_eq!(long["display_name"], "Sol (Long context)");
        assert_eq!(long["input_modalities"], json!(["image"]));
        let old = catalogue(&models());
        assert!(
            old["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| !entry["id"].as_str().unwrap().contains(':'))
        );
    }

    #[test]
    fn six_two_long_variant_requires_declared_headroom() {
        for max in [499_999, 500_000] {
            let model = json!({
                "slug": "gpt-6.2-sol", "visibility": "list",
                "context_window": 500_000, "max_context_window": max,
            });
            let wire = catalogue(std::slice::from_ref(&model));
            assert_eq!(wire["models"].as_array().unwrap().len(), 1);
            let list = openai_list(&[model]);
            assert_eq!(list["data"].as_array().unwrap().len(), 1);
            assert!(find(&list["data"], "gpt-6.2-sol:long").is_none());
        }
    }

    #[test]
    fn input_modalities_are_a_supported_intersection_not_a_default() {
        for (declared, expected) in [
            (json!(["audio", "video", "future"]), json!([])),
            (json!(["image", "audio"]), json!(["image"])),
            (json!(["text", "future"]), json!(["text"])),
            (json!([]), json!([])),
            (Value::Null, json!([])),
            (json!("text"), json!([])),
            (json!([null, 42, "text"]), json!(["text"])),
        ] {
            let model = json!({"input_modalities": declared});
            assert_eq!(
                catalogue(&[model])["models"][0]["input_modalities"],
                expected
            );
        }
        assert_eq!(
            catalogue(&[json!({})])["models"][0]["input_modalities"],
            json!([])
        );
    }

    #[test]
    fn a_model_without_levels_gets_none_invented() {
        let mut model = models()[0].clone();
        model
            .as_object_mut()
            .unwrap()
            .remove("supported_reasoning_levels");
        assert!(reasoning_levels(&model).is_empty());
    }

    #[test]
    fn the_openai_list_hides_what_the_catalogue_flags() {
        let list = openai_list(&models());
        assert_eq!(list["object"], "list");

        assert!(find(&list["data"], "gpt-6-sol").is_some());
        assert!(find(&list["data"], "gpt-reserve").is_none());
        assert!(find(&list["data"], "codex-auto-review").is_none());
    }

    /// The variant is a budget label, so it exists only where it buys something
    /// and only for the model people actually run.
    #[test]
    fn measured_sol_models_get_long_variants() {
        let mut models = models();
        let mut six_one = models[1].clone();
        six_one["slug"] = json!("gpt-6.1-sol");
        six_one["display_name"] = json!("GPT-6.1-Sol");
        models.push(six_one);
        let list = openai_list(&models);
        let data = &list["data"];

        assert_eq!(
            find(data, "gpt-6.1-sol").unwrap()["context_length"],
            272_000
        );
        assert_eq!(
            find(data, "gpt-6.1-sol:long").unwrap()["context_length"],
            872_000
        );
        assert_eq!(
            find(data, "gpt-6.1-sol").unwrap()["reasoning_levels"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(find(data, "gpt-6-sol").unwrap()["context_length"], 272_000);
        assert_eq!(
            find(data, "gpt-6-sol:long").unwrap()["context_length"],
            872_000
        );
        assert_eq!(
            find(data, "gpt-5.6-sol").unwrap()["context_length"],
            272_000
        );
        assert_eq!(
            find(data, "gpt-5.6-sol:long").unwrap()["context_length"],
            872_000
        );

        // Would qualify by `max > default`, but is not offered.
        assert!(find(data, "gpt-6-astra:long").is_none());
        assert!(find(data, "gpt-6-luna:long").is_none());
        assert!(find(data, "gpt-5.6-terra:long").is_none());
        // No headroom at all — a variant would be pure noise.
        assert!(find(data, "gpt-5.5:long").is_none());
    }

    /// Both ids reach the same model: the daemon sends no context field, so the
    /// requests are byte-identical.
    #[test]
    fn the_variant_suffix_is_stripped_for_the_backend() {
        assert_eq!(wire_model("gpt-6.1-sol:long"), "gpt-6.1-sol");
        assert_eq!(wire_model("gpt-6.1-sol"), "gpt-6.1-sol");
        assert_eq!(wire_model("gpt-6-sol:long"), "gpt-6-sol");
        assert_eq!(wire_model("gpt-6-sol"), "gpt-6-sol");
        assert_eq!(wire_model("gpt-5.6-sol:long"), "gpt-5.6-sol");
        assert_eq!(wire_model("gpt-5.6-sol"), "gpt-5.6-sol");
        assert_eq!(wire_model("gpt-5.3-codex-spark"), "gpt-5.3-codex-spark");
    }
}
