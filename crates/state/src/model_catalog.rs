use codex_companion_core::{CompanionError, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const MANAGED_MODEL_CATALOG_FILENAME: &str = "codex-companion-model-catalog.json";
const MODELS_CACHE_FILENAME: &str = "models_cache.json";
const MODEL_CATALOG_MAX_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_MODEL_SLUG: &str = "gpt-5.6-sol";

pub(crate) fn managed_model_catalog_path(codex_dir: &Path) -> PathBuf {
    codex_dir.join(MANAGED_MODEL_CATALOG_FILENAME)
}

#[cfg(test)]
pub(crate) fn visible_cached_model_slugs(codex_dir: &Path) -> Vec<String> {
    let mut seen = BTreeSet::new();
    load_cached_models(codex_dir)
        .into_iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) != Some("hide"))
        .filter_map(|model| model_slug(&model).map(str::trim).map(str::to_string))
        .filter(|slug| !slug.is_empty() && seen.insert(slug.clone()))
        .collect()
}

pub(crate) fn normalized_model_slugs(
    requested: &[String],
    configured_model: Option<&str>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in configured_model
        .into_iter()
        .chain(requested.iter().map(String::as_str))
    {
        let model = model.trim();
        if !codex_companion_core::is_gpt_text_model(model) || !seen.insert(model.to_string()) {
            continue;
        }
        models.push(model.to_string());
    }
    if models.is_empty() {
        models.push(DEFAULT_MODEL_SLUG.to_string());
    }
    models
}

pub(crate) fn build_model_catalog(codex_dir: &Path, model_slugs: &[String]) -> Result<Vec<u8>> {
    let fallback = fallback_template()?;
    let cached_models = load_cached_models(codex_dir);
    let models = model_slugs
        .iter()
        .enumerate()
        .map(|(priority, slug)| {
            let exact = cached_models
                .iter()
                .find(|model| model_slug(model).is_some_and(|value| value == slug))
                .cloned();
            let exact_match = exact.is_some();
            let mut entry = exact.unwrap_or_else(|| fallback.clone());
            // Repair the exact model before filling structural defaults. Never
            // copy another cached model's context, instructions, or capabilities.
            if exact_match {
                codex_companion_core::repair_codex_model_metadata(&mut entry);
            } else if codex_companion_core::known_codex_context_limits(slug).is_some() {
                for field in [
                    "context_window",
                    "max_context_window",
                    "auto_compact_token_limit",
                    "default_reasoning_level",
                    "supported_reasoning_levels",
                ] {
                    entry.as_object_mut().unwrap().remove(field);
                }
                entry["slug"] = json!(slug);
                codex_companion_core::repair_codex_model_metadata(&mut entry);
            }
            let had_multi_agent = entry.get("multi_agent_version").is_some() && exact_match;
            let had_reasoning = entry.get("supported_reasoning_levels").is_some() && exact_match;
            merge_missing_fields(&mut entry, &fallback);
            if exact_match && !had_multi_agent {
                entry.as_object_mut().unwrap().remove("multi_agent_version");
            }
            if exact_match && !had_reasoning {
                remove_ultra_reasoning(entry.as_object_mut().unwrap());
            }
            customize_entry(&mut entry, slug, priority, exact_match);
            codex_companion_core::repair_codex_model_metadata(&mut entry);
            entry
        })
        .collect::<Vec<_>>();

    let mut text = serde_json::to_vec_pretty(&json!({ "models": models })).map_err(|source| {
        CompanionError::InvalidConfig(format!("序列化 Codex 模型目录失败: {source}"))
    })?;
    text.push(b'\n');
    Ok(text)
}

pub(crate) fn load_cached_models(codex_dir: &Path) -> Vec<Value> {
    let path = codex_dir.join(MODELS_CACHE_FILENAME);
    let Ok(metadata) = fs::metadata(&path) else {
        return Vec::new();
    };
    if metadata.len() > MODEL_CATALOG_MAX_BYTES {
        return Vec::new();
    }
    fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|catalog| catalog.get("models").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

fn fallback_template() -> Result<Value> {
    serde_json::from_str(codex_companion_core::CODEX_MODEL_CATALOG_TEMPLATE).map_err(|source| {
        CompanionError::InvalidConfig(format!("内置 Codex 模型目录模板无效: {source}"))
    })
}

fn model_slug(model: &Value) -> Option<&str> {
    model.get("slug").and_then(Value::as_str)
}

fn merge_missing_fields(entry: &mut Value, fallback: &Value) {
    let (Some(entry), Some(fallback)) = (entry.as_object_mut(), fallback.as_object()) else {
        return;
    };
    for (key, value) in fallback {
        entry.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

fn customize_entry(entry: &mut Value, slug: &str, priority: usize, exact_match: bool) {
    entry["slug"] = json!(slug);
    codex_companion_core::repair_codex_model_metadata(entry);
    let Some(entry) = entry.as_object_mut() else {
        return;
    };
    entry.insert("slug".to_string(), Value::String(slug.to_string()));
    if !exact_match {
        entry.insert("display_name".to_string(), Value::String(slug.to_string()));
        entry.insert("description".to_string(), Value::String(slug.to_string()));
    }
    entry.insert("priority".to_string(), json!(1000 + priority));
    entry.insert("additional_speed_tiers".to_string(), json!([]));
    entry.insert("service_tiers".to_string(), json!([]));
    entry.insert("availability_nux".to_string(), Value::Null);
    entry.insert("upgrade".to_string(), Value::Null);

    if exact_match {
        // Native catalogs are authoritative, including newly introduced models.
        return;
    }
    if known_ultra_model(slug) {
        ensure_ultra_reasoning(entry);
        entry.insert(
            "multi_agent_version".to_string(),
            Value::String("v2".to_string()),
        );
    } else {
        remove_ultra_reasoning(entry);
        entry.remove("multi_agent_version");
    }
}

fn known_ultra_model(slug: &str) -> bool {
    codex_companion_core::known_codex_ultra_model(slug)
}

fn ensure_ultra_reasoning(entry: &mut Map<String, Value>) {
    let levels = entry
        .entry("supported_reasoning_levels".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(levels) = levels.as_array_mut() else {
        return;
    };
    if levels
        .iter()
        .any(|level| level.get("effort").and_then(Value::as_str) == Some("ultra"))
    {
        return;
    }
    levels.push(json!({
        "effort": "ultra",
        "description": "Maximum reasoning with automatic task delegation"
    }));
}

fn remove_ultra_reasoning(entry: &mut Map<String, Value>) {
    if let Some(levels) = entry
        .get_mut("supported_reasoning_levels")
        .and_then(Value::as_array_mut)
    {
        levels.retain(|level| level.get("effort").and_then(Value::as_str) != Some("ultra"));
    }
    if entry.get("default_reasoning_level").and_then(Value::as_str) == Some("ultra") {
        entry.insert(
            "default_reasoning_level".to_string(),
            Value::String("high".to_string()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn current_and_future_native_models_keep_their_capabilities() {
        let temp = tempfile::tempdir().unwrap();
        let slugs = [
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-next",
        ];
        let models = slugs.iter().map(|slug|json!({"slug":slug,"display_name":"Native name",
            "context_window":500_000,"max_context_window":872_000,"auto_compact_token_limit":430_000,
            "supported_reasoning_levels":[{"effort":"high"},{"effort":"ultra"}],"default_reasoning_level":"ultra",
            "multi_agent_version":"v3","comp_hash":"next-format","input_modalities":["text"],"use_responses_lite":true})).collect::<Vec<_>>();
        fs::write(
            temp.path().join(MODELS_CACHE_FILENAME),
            json!({"models":models}).to_string(),
        )
        .unwrap();
        let catalog: Value = serde_json::from_slice(
            &build_model_catalog(temp.path(), &slugs.map(str::to_owned)).unwrap(),
        )
        .unwrap();
        for model in catalog["models"].as_array().unwrap() {
            assert_eq!(model["multi_agent_version"], "v3");
            assert_eq!(model["default_reasoning_level"], "ultra");
            assert_eq!(model["input_modalities"], json!(["text"]));
            assert_eq!(model["context_window"], 500_000);
            assert_eq!(model["auto_compact_token_limit"], 430_000);
            assert_eq!(model["comp_hash"], "next-format");
            assert_eq!(model["use_responses_lite"], true);
        }
    }

    #[test]
    fn new_models_do_not_borrow_old_cached_model_capabilities() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join(MODELS_CACHE_FILENAME),
            json!({"models":[{
            "slug":"gpt-5.6-sol","context_window":64_000,"input_modalities":["text"],
            "base_instructions":"old model instructions","tool_mode":"old"}]})
            .to_string(),
        )
        .unwrap();
        let catalog: Value = serde_json::from_slice(
            &build_model_catalog(temp.path(), &["gpt-6.2-sol".into(), "gpt-6.2-astra".into()])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(catalog["models"][0]["context_window"], 500_000);
        assert_eq!(catalog["models"][1]["context_window"], 272_000);
        for model in catalog["models"].as_array().unwrap() {
            assert_eq!(model["multi_agent_version"], "v2");
            assert_ne!(model["base_instructions"], "old model instructions");
            assert!(model["input_modalities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "image"));
        }
    }

    #[test]
    fn stale_gpt6_none_reasoning_is_repaired_when_generating_catalog() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(MODELS_CACHE_FILENAME), json!({"models":[
            {"slug":"gpt-6-sol","supported_reasoning_levels":[{"effort":"none"}],"default_reasoning_level":"none"},
            {"slug":"gpt-6-luna","supported_reasoning_levels":[{"effort":"none"}],"default_reasoning_level":"none"}
        ]}).to_string()).unwrap();
        let bytes =
            build_model_catalog(temp.path(), &["gpt-6-sol".into(), "gpt-6-luna".into()]).unwrap();
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        for (index, ultra) in [(0, true), (1, false)] {
            let model = &catalog["models"][index];
            assert_eq!(model["default_reasoning_level"], "medium");
            assert_eq!(
                model["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["effort"] == "ultra"),
                ultra
            );
            assert!(model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["effort"] == "max"));
        }
    }

    #[test]
    fn new_sol_does_not_inherit_old_sol_limits_or_reasoning() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = build_model_catalog(temp.path(), &["gpt-6.1-sol".into()]).unwrap();
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        let model = &catalog["models"][0];
        assert_eq!(model["context_window"], 1_050_000);
        assert_eq!(model["default_reasoning_level"], "medium");
        assert_eq!(model["auto_compact_token_limit"], 945_000);
        assert!(model.get("multi_agent_version").is_none());
        assert!(model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|level| level["effort"] != "ultra"));
    }

    #[test]
    fn new_terra_does_not_inherit_old_sol_limits_or_reasoning() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = build_model_catalog(temp.path(), &["gpt-6.1-terra".into()]).unwrap();
        let catalog: Value = serde_json::from_slice(&bytes).unwrap();
        let model = &catalog["models"][0];
        assert_eq!(model["display_name"], "GPT-6.1 Terra");
        assert_eq!(model["context_window"], 1_050_000);
        assert_eq!(model["auto_compact_token_limit"], 829_800);
        assert_eq!(model["default_reasoning_level"], "medium");
        assert!(model.get("multi_agent_version").is_none());
        assert!(model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|level| level["effort"] != "ultra"));
    }

    #[test]
    fn terra_catalog_uses_own_defaults_with_borrowed_or_incomplete_cache() {
        for cached in [
            json!({"slug":"gpt-5.6-sol", "context_window":64_000,
                "auto_compact_token_limit":50_000, "default_reasoning_level":"low",
                "supported_reasoning_levels":[{"effort":"ultra"}]}),
            json!({"slug":"gpt-6.1-terra"}),
        ] {
            let temp = tempfile::tempdir().unwrap();
            fs::write(
                temp.path().join(MODELS_CACHE_FILENAME),
                json!({"models":[cached]}).to_string(),
            )
            .unwrap();
            let bytes = build_model_catalog(temp.path(), &["gpt-6.1-terra".into()]).unwrap();
            let catalog: Value = serde_json::from_slice(&bytes).unwrap();
            let model = &catalog["models"][0];
            assert_eq!(model["context_window"], 1_050_000);
            assert_eq!(model["max_context_window"], 1_050_000);
            assert_eq!(model["auto_compact_token_limit"], 829_800);
            assert!(model.get("multi_agent_version").is_none());
            assert_eq!(
                model["supported_reasoning_levels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|level| level["effort"].as_str())
                    .collect::<Vec<_>>(),
                vec!["none", "low", "medium", "high", "xhigh", "max"]
            );
        }
    }

    #[test]
    fn configured_model_is_first_and_duplicates_are_removed() {
        let models = normalized_model_slugs(
            &[
                "gpt-5.6-terra".to_string(),
                "gpt-5.6-sol".to_string(),
                "default".to_string(),
            ],
            Some("gpt-5.6-sol"),
        );

        assert_eq!(models, vec!["gpt-5.6-sol", "gpt-5.6-terra"]);
    }

    #[test]
    fn visible_cached_models_exclude_hidden_and_duplicate_entries() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join(MODELS_CACHE_FILENAME),
            json!({
                "models": [
                    {"slug": "gpt-visible", "visibility": "list"},
                    {"slug": "gpt-hidden", "visibility": "hide"},
                    {"slug": "gpt-visible", "visibility": "list"}
                ]
            })
            .to_string(),
        )
        .expect("cache");

        assert_eq!(visible_cached_model_slugs(temp.path()), vec!["gpt-visible"]);
    }

    #[test]
    fn falls_back_to_ultra_capable_sol_model() {
        assert_eq!(normalized_model_slugs(&[], None), vec![DEFAULT_MODEL_SLUG]);
    }

    #[test]
    fn generated_catalog_keeps_ultra_and_does_not_advertise_fast_tier() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bytes =
            build_model_catalog(temp.path(), &["gpt-5.6-sol".to_string()]).expect("catalog");
        let catalog: Value = serde_json::from_slice(&bytes).expect("json");
        let model = &catalog["models"][0];

        assert_eq!(model["slug"], "gpt-5.6-sol");
        assert_eq!(model["display_name"], "GPT-5.6 Sol");
        assert!(model["supported_reasoning_levels"]
            .as_array()
            .expect("levels")
            .iter()
            .any(|level| level["effort"] == "ultra"));
        assert_eq!(model["multi_agent_version"], "v2");
        assert_eq!(model["context_window"], 272_000);
        assert_eq!(model["max_context_window"], 921_000);
        assert_eq!(model["auto_compact_token_limit"], 244_800);
        assert_eq!(model["service_tiers"], json!([]));
        assert_eq!(model["additional_speed_tiers"], json!([]));
    }

    #[test]
    fn exact_native_reasoning_and_multi_agent_version_are_preserved() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join(MODELS_CACHE_FILENAME),
            json!({
                "models": [{
                    "slug": "gpt-5.6-sol",
                    "display_name": "Sol",
                    "description": "Sol",
                    "base_instructions": "test",
                    "supported_reasoning_levels": [{"effort": "max"}],
                    "multi_agent_version": "v1"
                }]
            })
            .to_string(),
        )
        .expect("cache");

        let bytes =
            build_model_catalog(temp.path(), &["gpt-5.6-sol".to_string()]).expect("catalog");
        let catalog: Value = serde_json::from_slice(&bytes).expect("json");
        let model = &catalog["models"][0];

        assert_eq!(model["multi_agent_version"], "v1");
        assert_eq!(
            model["supported_reasoning_levels"],
            json!([{"effort":"max"}])
        );
    }

    #[test]
    fn unknown_model_does_not_inherit_ultra_or_multi_agent_v2() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bytes =
            build_model_catalog(temp.path(), &["custom-model".to_string()]).expect("catalog");
        let catalog: Value = serde_json::from_slice(&bytes).expect("json");
        let model = &catalog["models"][0];

        assert!(!model["supported_reasoning_levels"]
            .as_array()
            .expect("levels")
            .iter()
            .any(|level| level["effort"] == "ultra"));
        assert!(model.get("multi_agent_version").is_none());
    }

    #[test]
    fn exact_cached_capabilities_win_for_models_without_ultra() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join(MODELS_CACHE_FILENAME),
            json!({
                "models": [{
                    "slug": "limited-model",
                    "display_name": "Limited",
                    "description": "Limited",
                    "base_instructions": "test",
                    "supported_reasoning_levels": [{"effort": "high"}]
                }]
            })
            .to_string(),
        )
        .expect("cache");

        let bytes =
            build_model_catalog(temp.path(), &["limited-model".to_string()]).expect("catalog");
        let catalog: Value = serde_json::from_slice(&bytes).expect("json");
        let levels = catalog["models"][0]["supported_reasoning_levels"]
            .as_array()
            .expect("levels");

        assert_eq!(catalog["models"][0]["display_name"], "Limited");
        assert!(!levels.iter().any(|level| level["effort"] == "ultra"));
        assert!(catalog["models"][0].get("multi_agent_version").is_none());
    }
}
