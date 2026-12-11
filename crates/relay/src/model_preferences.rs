use axum::http::HeaderMap;
use codex_companion_core::{ConfigStore, ProviderConfig};
use serde_json::{json, Value};

pub(crate) fn apply(
    store: &ConfigStore,
    provider: &ProviderConfig,
    headers: &mut HeaderMap,
    body: &mut Value,
    websocket: bool,
) -> Result<(), String> {
    let Some(model) = body["model"].as_str() else {
        return Ok(());
    };
    let preferences = codex_companion_core::load_model_preferences(store, &provider.id, model)
        .map_err(|e| e.to_string())?
        .or_else(|| {
            provider.model_map.get(model).and_then(|mapped| {
                codex_companion_core::load_model_preferences(store, &provider.id, mapped)
                    .ok()
                    .flatten()
            })
        });
    let preferences = preferences.unwrap_or_default();
    codex_companion_core::apply_codex_request_defaults(body, &preferences, true);
    if body.get("service_tier").is_none() {
        let config = store.load().map_err(|e| e.to_string())?;
        if let Some(tier) = config
            .relay
            .account_protection
            .providers
            .get(&provider.id)
            .and_then(|p| p.service_tier.as_deref())
            .filter(|v| matches!(*v, "default" | "priority" | "flex"))
        {
            body["service_tier"] = json!(tier);
        }
    }
    if provider.kind != codex_companion_core::ProviderKind::OfficialCodex
        || codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
    {
        return Ok(());
    }
    if let Some(lite) = preferences.responses_lite {
        const METADATA: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
        headers.remove(crate::responses_lite::HEADER);
        if let Some(metadata) = body
            .get_mut("client_metadata")
            .and_then(Value::as_object_mut)
        {
            metadata.remove(METADATA);
        }
        if lite {
            if websocket {
                if body.get("client_metadata").is_none_or(Value::is_null) {
                    body["client_metadata"] = json!({});
                }
                if let Some(metadata) = body["client_metadata"].as_object_mut() {
                    metadata.insert(METADATA.into(), json!("true"));
                }
            } else {
                headers.insert(
                    crate::responses_lite::HEADER,
                    axum::http::HeaderValue::from_static("true"),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_speed_is_a_fallback_below_model_and_explicit_request() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("config.json"));
        let provider:ProviderConfig=serde_json::from_value(json!({"id":"p","name":"p","kind":"openai_compatible","baseUrl":"https://api.example/v1","modelMap":{},"priority":0,"enabled":true})).unwrap();
        store
            .update(|config| {
                config.relay.account_protection.providers.insert(
                    "p".into(),
                    codex_companion_core::AccountPolicy {
                        service_tier: Some("flex".into()),
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .unwrap();
        let mut headers = HeaderMap::new();
        let mut body = json!({"model":"gpt-test"});
        apply(&store, &provider, &mut headers, &mut body, false).unwrap();
        assert_eq!(body["service_tier"], "flex");
        std::fs::write(
            root.path().join("codex-model-settings.json"),
            json!({"providers":{"p":{"gpt-test":{"serviceTier":"priority"}}}}).to_string(),
        )
        .unwrap();
        body = json!({"model":"gpt-test"});
        apply(&store, &provider, &mut headers, &mut body, true).unwrap();
        assert_eq!(body["service_tier"], "priority");
        body = json!({"model":"gpt-test","service_tier":"default"});
        apply(&store, &provider, &mut headers, &mut body, false).unwrap();
        assert_eq!(body["service_tier"], "default");
        assert!(!headers.contains_key(crate::responses_lite::HEADER));
    }
    #[test]
    fn next_request_observes_saved_preferences_without_overwriting_explicit_choices() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("config.json"));
        let provider:ProviderConfig=serde_json::from_value(json!({"id":"p","name":"p","kind":"official_codex","baseUrl":"https://chatgpt.com/backend-api/codex","modelMap":{},"priority":0,"enabled":true})).unwrap();
        std::fs::write(root.path().join("codex-model-settings.json"),json!({"providers":{"p":{"gpt-test":{"reasoningEffort":"high","serviceTier":"priority","responsesLite":true}}}}).to_string()).unwrap();
        let mut headers = HeaderMap::new();
        let mut body = json!({"model":"gpt-test","reasoning":{"effort":"low"}});
        apply(&store, &provider, &mut headers, &mut body, false).unwrap();
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(headers[crate::responses_lite::HEADER], "true");
        std::fs::write(
            root.path().join("codex-model-settings.json"),
            json!({"providers":{"p":{"gpt-test":{"responsesLite":false}}}}).to_string(),
        )
        .unwrap();
        body["client_metadata"] =
            json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
        apply(&store, &provider, &mut headers, &mut body, true).unwrap();
        assert!(!headers.contains_key(crate::responses_lite::HEADER));
        assert!(body["client_metadata"]
            .get("ws_request_header_x_openai_internal_codex_responses_lite")
            .is_none());
    }
}
