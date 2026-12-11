//! Opt-in Codex model preferences. Absent values preserve the native contract.
use crate::{CompanionError, ConfigStore, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexToolMode {
    Direct,
    CodeModeOnly,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodexChatReasoningField {
    ReasoningEffort,
    Thinking,
    EnableThinking,
    ReasoningSplit,
    Omit,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CodexModelPreferences {
    pub base_instructions: Option<String>,
    pub hosted_web_search_disabled: Option<bool>,
    pub chat_reasoning_field: Option<CodexChatReasoningField>,
    pub tool_mode: Option<CodexToolMode>,
    pub fast: Option<bool>,
    pub responses_lite: Option<bool>,
    pub service_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub display_name: Option<String>,
    /// Capability provenance prevents a renamed model inheriting stale capabilities.
    pub capability_model_id: Option<String>,
    pub input_modalities: Option<Vec<String>>,
    pub context_window: Option<u64>,
    pub max_context_window: Option<u64>,
    pub auto_compact_token_limit: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedAgentPreferences {
    pub enabled: bool,
    pub default_model: Option<String>,
    pub default_reasoning_effort: Option<String>,
    pub roles: BTreeMap<String, ManagedAgentRole>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedAgentRole {
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CodexSettingsDocument {
    pub revision: u64,
    pub providers: BTreeMap<String, BTreeMap<String, CodexModelPreferences>>,
    pub agents: ManagedAgentPreferences,
}

/// Atomic sidecar replacement makes a new preference visible on the next request.
pub fn load_model_preferences(
    store: &ConfigStore,
    provider_id: &str,
    model: &str,
) -> Result<Option<CodexModelPreferences>> {
    let path = store.data_dir().join("codex-model-settings.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(CompanionError::io(&path, error)),
    };
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(CompanionError::InvalidConfig("模型设置文件过大".into()));
    }
    let settings: CodexSettingsDocument =
        serde_json::from_slice(&bytes).map_err(|error| CompanionError::json(&path, error))?;
    Ok(settings
        .providers
        .get(provider_id)
        .and_then(|models| models.get(model))
        .cloned())
}

pub fn validate_codex_settings(settings: &CodexSettingsDocument) -> Result<()> {
    let invalid = |message: String| CompanionError::InvalidConfig(message);
    for (provider, models) in &settings.providers {
        if provider.trim().is_empty() || provider.len() > 256 || models.len() > 500 {
            return Err(invalid("模型设置中的服务商或模型数量无效".into()));
        }
        for (model, preferences) in models {
            if !valid_gpt_model_id(model) {
                return Err(invalid(format!("仅支持有效的 GPT 模型 ID：{model}")));
            }
            if preferences
                .base_instructions
                .as_ref()
                .is_some_and(|value| value.len() > 256 * 1024 || value.contains('\0'))
            {
                return Err(invalid(format!("{model} 的基础指令过长或包含无效字符")));
            }
            let capabilities = preferences.input_modalities.is_some()
                || preferences.context_window.is_some()
                || preferences.max_context_window.is_some()
                || preferences.auto_compact_token_limit.is_some();
            if capabilities && preferences.capability_model_id.as_deref() != Some(model.as_str()) {
                return Err(invalid(format!(
                    "{model} 的能力来源已改变，请重新选择能力；不能继承旧模型设置"
                )));
            }
            if let Some(modalities) = &preferences.input_modalities {
                if modalities.is_empty()
                    || modalities.len() > 2
                    || !modalities.iter().any(|v| v == "text")
                    || modalities.iter().any(|v| v != "text" && v != "image")
                {
                    return Err(invalid(format!(
                        "{model} 的输入能力必须包含 text，可选 image"
                    )));
                }
            }
            for count in [
                preferences.context_window,
                preferences.max_context_window,
                preferences.auto_compact_token_limit,
            ]
            .into_iter()
            .flatten()
            {
                if count == 0 || count > 100_000_000 {
                    return Err(invalid(format!(
                        "{model} 的上下文数值必须在 1～100000000 之间"
                    )));
                }
            }
            if preferences
                .context_window
                .zip(preferences.max_context_window)
                .is_some_and(|(a, b)| a > b)
                || preferences
                    .auto_compact_token_limit
                    .zip(preferences.context_window)
                    .is_some_and(|(a, b)| a > b)
            {
                return Err(invalid(format!(
                    "{model} 的压缩阈值、上下文和最大上下文顺序无效"
                )));
            }
            if preferences
                .service_tier
                .as_deref()
                .is_some_and(|v| !matches!(v, "default" | "priority" | "flex"))
            {
                return Err(invalid(format!("{model} 的服务档位无效")));
            }
            validate_effort(preferences.reasoning_effort.as_deref())?;
            if preferences.display_name.as_ref().is_some_and(|v| {
                v.trim().is_empty() || v.len() > 256 || v.chars().any(char::is_control)
            }) {
                return Err(invalid(format!("{model} 的显示名称无效")));
            }
        }
    }
    if settings.agents.roles.len() > 32 {
        return Err(invalid("最多配置 32 个受管角色".into()));
    }
    if settings
        .agents
        .default_model
        .as_deref()
        .is_some_and(|v| !valid_gpt_model_id(v))
    {
        return Err(invalid("子代理默认模型必须是 GPT 模型".into()));
    }
    validate_effort(settings.agents.default_reasoning_effort.as_deref())?;
    for (role, entry) in &settings.agents.roles {
        if role.is_empty()
            || role.len() > 48
            || !role.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !valid_gpt_model_id(&entry.model)
            || entry.description.trim().is_empty()
            || entry.description.len() > 2000
        {
            return Err(invalid(format!("子代理角色 {role} 的名称、模型或描述无效")));
        }
        validate_effort(entry.reasoning_effort.as_deref())?;
    }
    Ok(())
}

fn valid_gpt_model_id(id: &str) -> bool {
    is_gpt_text_model(id)
        && id.len() > 4
        && id.len() <= 256
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// Image-generation models use a different endpoint and cannot run Codex turns.
pub fn is_gpt_text_model(id: &str) -> bool {
    id.starts_with("gpt-") && !id.starts_with("gpt-image")
}

fn validate_effort(effort: Option<&str>) -> Result<()> {
    if effort.is_some_and(|v| {
        v.is_empty() || v.len() > 64 || !v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    }) {
        return Err(CompanionError::InvalidConfig("推理强度无效".into()));
    }
    Ok(())
}

/// Only native Responses catalogs may advertise tool mode or Responses Lite.
/// `native_source` is the exact upstream model, never a template from another ID.
pub fn apply_codex_model_preferences(
    entry: &mut Value,
    preferences: &CodexModelPreferences,
    native_responses: bool,
    native_source: Option<&Value>,
) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    if let Some(instructions) = preferences
        .base_instructions
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        object.insert("base_instructions".into(), json!(instructions));
        let messages = object.entry("model_messages").or_insert_with(|| json!({}));
        if !messages.is_object() {
            *messages = json!({});
        }
        messages["instructions_template"] = json!(instructions);
    }
    if preferences.hosted_web_search_disabled == Some(true) {
        object.insert("web_search".into(), json!("disabled"));
    }
    if native_responses {
        if let Some(mode) = preferences.tool_mode {
            object.insert("tool_mode".into(), json!(mode));
        }
        if let Some(lite) = preferences.responses_lite {
            object.insert("use_responses_lite".into(), json!(lite));
        }
    }
    if let Some(fast) = preferences.fast {
        for field in ["additional_speed_tiers", "service_tiers"] {
            let tiers = if fast {
                native_source
                    .and_then(|v| v.get(field))
                    .cloned()
                    .unwrap_or_else(|| json!([]))
            } else {
                json!([])
            };
            object.insert(field.into(), tiers);
        }
    }
    if let Some(tier) = &preferences.service_tier {
        object.insert("default_service_tier".into(), json!(tier));
    }
    if let Some(effort) = &preferences.reasoning_effort {
        object.insert("default_reasoning_level".into(), json!(effort));
    }
    if let Some(name) = &preferences.display_name {
        object.insert("display_name".into(), json!(name));
    }
    if object.get("slug").and_then(Value::as_str) == preferences.capability_model_id.as_deref() {
        if let Some(modalities) = &preferences.input_modalities {
            object.insert("input_modalities".into(), json!(modalities));
        }
        for (field, value) in [
            ("context_window", preferences.context_window),
            ("max_context_window", preferences.max_context_window),
            (
                "auto_compact_token_limit",
                preferences.auto_compact_token_limit,
            ),
        ] {
            if let Some(value) = value {
                object.insert(field.into(), json!(value));
            }
        }
    }
}

/// Apply defaults only. Explicit client choices always win; Lite is a catalog/header contract.
pub fn apply_codex_request_defaults(
    body: &mut Value,
    preferences: &CodexModelPreferences,
    native_responses: bool,
) {
    apply_codex_hosted_web_search_policy(body, preferences);
    if !native_responses {
        return;
    }
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if let Some(tier) = &preferences.service_tier {
        object.entry("service_tier").or_insert_with(|| json!(tier));
    }
    if let Some(effort) = &preferences.reasoning_effort {
        let reasoning = object.entry("reasoning").or_insert_with(|| json!({}));
        if let Some(reasoning) = reasoning.as_object_mut() {
            reasoning.entry("effort").or_insert_with(|| json!(effort));
        }
    }
}

fn hosted_web_search_tool(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11")
    )
}

/// Tool identity is determined by `type`, never a function's user-chosen name.
pub fn apply_codex_hosted_web_search_policy(body: &mut Value, preferences: &CodexModelPreferences) {
    if preferences.hosted_web_search_disabled != Some(true) {
        return;
    }
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| !hosted_web_search_tool(tool));
    }
    let no_tools = object
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let mut remove_choice = object
        .get("tool_choice")
        .is_some_and(hosted_web_search_tool)
        || (no_tools && object.get("tool_choice").and_then(Value::as_str) == Some("required"));
    if let Some(choice) = object.get_mut("tool_choice") {
        if choice.get("type").and_then(Value::as_str) == Some("allowed_tools") {
            if let Some(tools) = choice.get_mut("tools").and_then(Value::as_array_mut) {
                tools.retain(|tool| !hosted_web_search_tool(tool));
                remove_choice |= tools.is_empty();
            }
        }
    }
    if remove_choice {
        object.remove("tool_choice");
    }
}

/// Called after Responses-to-Chat conversion, which already carries reasoning_effort.
/// Selecting a toggle field never fabricates a token budget or changes effort.
pub fn apply_codex_chat_reasoning_field(body: &mut Value, preferences: &CodexModelPreferences) {
    let Some(field) = preferences.chat_reasoning_field else {
        return;
    };
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let effort = object
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string);
    for key in ["thinking", "enable_thinking", "reasoning_split"] {
        object.remove(key);
    }
    let Some(effort) = effort else {
        return;
    };
    let enabled = !matches!(effort.as_str(), "none" | "off");
    match field {
        CodexChatReasoningField::ReasoningEffort | CodexChatReasoningField::Omit => {}
        CodexChatReasoningField::Thinking => {
            object.insert(
                "thinking".into(),
                json!({"type":if enabled{"enabled"}else{"disabled"}}),
            );
        }
        CodexChatReasoningField::EnableThinking => {
            object.insert("enable_thinking".into(), json!(enabled));
        }
        CodexChatReasoningField::ReasoningSplit => {
            object.insert("reasoning_split".into(), json!(enabled));
        }
    }
}

pub fn official_subagent_model_eligible(model: &Value) -> bool {
    model
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(valid_gpt_model_id)
        && model.get("visibility").and_then(Value::as_str) == Some("list")
        && model.get("published").and_then(Value::as_bool) != Some(false)
        && model.get("disable_subagents").and_then(Value::as_bool) != Some(true)
        && model.get("supports_subagents").and_then(Value::as_bool) != Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn instructions_override_both_contracts_and_empty_value_preserves_upstream() {
        let mut catalog = json!({"slug":"gpt-6.2-sol","base_instructions":"old","model_messages":{"instructions_template":"old","other":"preserved"},"supports_search_tool":true});
        let prefs = CodexModelPreferences {
            base_instructions: Some("Custom identity".into()),
            hosted_web_search_disabled: Some(true),
            ..Default::default()
        };
        apply_codex_model_preferences(&mut catalog, &prefs, true, None);
        assert_eq!(catalog["base_instructions"], "Custom identity");
        assert_eq!(
            catalog["model_messages"]["instructions_template"],
            "Custom identity"
        );
        assert_eq!(catalog["model_messages"]["other"], "preserved");
        assert_eq!(catalog["supports_search_tool"], true);
        assert_eq!(catalog["web_search"], "disabled");
        let before = catalog.clone();
        apply_codex_model_preferences(
            &mut catalog,
            &CodexModelPreferences {
                base_instructions: Some("".into()),
                ..Default::default()
            },
            true,
            None,
        );
        assert_eq!(catalog, before);
    }
    #[test]
    fn hosted_search_filter_preserves_named_functions_and_repairs_forced_choice() {
        let prefs = CodexModelPreferences {
            hosted_web_search_disabled: Some(true),
            ..Default::default()
        };
        let mut body = json!({"tools":[{"type":"web_search"},{"type":"function","name":"web_search"},{"type":"web_search_preview"}],"tool_choice":{"type":"web_search"}});
        apply_codex_hosted_web_search_policy(&mut body, &prefs);
        assert_eq!(
            body["tools"],
            json!([{"type":"function","name":"web_search"}])
        );
        assert!(body.get("tool_choice").is_none());
        body["tool_choice"] = json!({"type":"function","name":"web_search"});
        apply_codex_hosted_web_search_policy(&mut body, &prefs);
        assert_eq!(body["tool_choice"]["type"], "function");
        body["tool_choice"] = json!({"type":"allowed_tools","tools":[{"type":"web_search"}]});
        apply_codex_hosted_web_search_policy(&mut body, &prefs);
        assert!(body.get("tool_choice").is_none());
    }
    #[test]
    fn chat_reasoning_toggle_keeps_effort_and_default_contract() {
        let original = json!({"reasoning_effort":"high","thinking":{"type":"enabled","budget_tokens":1000},"enable_thinking":true});
        let mut body = original.clone();
        apply_codex_chat_reasoning_field(&mut body, &CodexModelPreferences::default());
        assert_eq!(body, original);
        for field in [
            CodexChatReasoningField::ReasoningEffort,
            CodexChatReasoningField::Thinking,
            CodexChatReasoningField::EnableThinking,
            CodexChatReasoningField::ReasoningSplit,
            CodexChatReasoningField::Omit,
        ] {
            let mut body = original.clone();
            apply_codex_chat_reasoning_field(
                &mut body,
                &CodexModelPreferences {
                    chat_reasoning_field: Some(field),
                    ..Default::default()
                },
            );
            assert_eq!(body["reasoning_effort"], "high");
            if field == CodexChatReasoningField::Omit {
                assert!(body.get("thinking").is_none());
                assert!(body.get("enable_thinking").is_none());
                assert!(body.get("reasoning_split").is_none());
            }
        }
        let mut body = json!({"reasoning_effort":"none"});
        apply_codex_chat_reasoning_field(
            &mut body,
            &CodexModelPreferences {
                chat_reasoning_field: Some(CodexChatReasoningField::EnableThinking),
                ..Default::default()
            },
        );
        assert_eq!(body["enable_thinking"], false);
    }
    #[test]
    fn absent_preferences_preserve_catalog_and_explicit_request_choices() {
        let mut catalog =
            json!({"slug":"gpt-6.2-sol","tool_mode":"code_mode_only","use_responses_lite":true});
        let original = catalog.clone();
        apply_codex_model_preferences(&mut catalog, &CodexModelPreferences::default(), true, None);
        assert_eq!(catalog, original);
        let mut request = json!({"service_tier":"flex","reasoning":{"effort":"high"}});
        let original = request.clone();
        apply_codex_request_defaults(
            &mut request,
            &CodexModelPreferences {
                service_tier: Some("priority".into()),
                reasoning_effort: Some("low".into()),
                ..Default::default()
            },
            true,
        );
        assert_eq!(request, original);
    }
    #[test]
    fn renamed_capabilities_are_rejected_and_not_projected() {
        let preferences = CodexModelPreferences {
            capability_model_id: Some("gpt-old".into()),
            input_modalities: Some(vec!["text".into()]),
            ..Default::default()
        };
        let settings = CodexSettingsDocument {
            providers: BTreeMap::from([(
                "p".into(),
                BTreeMap::from([("gpt-new".into(), preferences.clone())]),
            )]),
            ..Default::default()
        };
        assert!(validate_codex_settings(&settings).is_err());
        let mut catalog = json!({"slug":"gpt-new","input_modalities":["text","image"]});
        apply_codex_model_preferences(&mut catalog, &preferences, true, None);
        assert_eq!(catalog["input_modalities"], json!(["text", "image"]));
    }
    #[test]
    fn tool_mode_is_native_only_and_fast_uses_exact_metadata() {
        let preferences = CodexModelPreferences {
            tool_mode: Some(CodexToolMode::Direct),
            responses_lite: Some(false),
            fast: Some(true),
            ..Default::default()
        };
        let mut catalog = json!({"slug":"gpt-test","tool_mode":"code_mode_only"});
        apply_codex_model_preferences(&mut catalog, &preferences, false, None);
        assert_eq!(catalog["tool_mode"], "code_mode_only");
        assert!(catalog.get("use_responses_lite").is_none());
        assert_eq!(catalog["service_tiers"], json!([]));
        apply_codex_model_preferences(
            &mut catalog,
            &preferences,
            true,
            Some(&json!({"service_tiers":[{"id":"priority"}]})),
        );
        assert_eq!(catalog["tool_mode"], "direct");
        assert_eq!(catalog["service_tiers"][0]["id"], "priority");
    }
    #[test]
    fn official_agent_filter_rejects_hidden_unpublished_and_disabled_models() {
        for extra in [
            json!({"visibility":"hide"}),
            json!({"published":false}),
            json!({"disable_subagents":true}),
            json!({"supports_subagents":false}),
        ] {
            let mut model = json!({"slug":"gpt-6.2-sol","visibility":"list"});
            model
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(!official_subagent_model_eligible(&model));
        }
        assert!(official_subagent_model_eligible(
            &json!({"slug":"gpt-6.2-sol","visibility":"list"})
        ));
    }
}
