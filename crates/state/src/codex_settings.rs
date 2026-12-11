use codex_companion_core::{
    apply_codex_model_preferences, atomic_write_private_file, official_subagent_model_eligible,
    provider_endpoint_is_chat_completions, validate_codex_settings, CodexSettingsDocument,
    CompanionError, ConfigStore, ProviderKind, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

const SETTINGS_FILE: &str = "codex-model-settings.json";
const CATALOG_FILE: &str = "codex-companion/preferences-model-catalog.json";
const JOURNAL_FILE: &str = "codex-companion/model-settings-ownership.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSettingsProvider {
    pub id: String,
    pub name: String,
    pub official: bool,
    pub native_responses: bool,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSettingsModel {
    pub id: String,
    pub display_name: String,
    pub reasoning_efforts: Vec<String>,
    pub service_tiers: Vec<String>,
    pub input_modalities: Vec<String>,
    pub context_window: Option<u64>,
    pub max_context_window: Option<u64>,
    pub auto_compact_token_limit: Option<u64>,
    pub official_subagent_eligible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSettingsSnapshot {
    pub settings: CodexSettingsDocument,
    pub providers: Vec<CodexSettingsProvider>,
    pub models: Vec<CodexSettingsModel>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSettingsApplyReport {
    pub changed: bool,
    pub restart_required: bool,
    pub warnings: Vec<String>,
}

pub fn read_codex_settings(store: &ConfigStore) -> Result<CodexSettingsDocument> {
    let path = store.data_dir().join(SETTINGS_FILE);
    if !path.exists() {
        return Ok(CodexSettingsDocument::default());
    }
    let bytes = fs::read(&path).map_err(|e| CompanionError::io(&path, e))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(CompanionError::InvalidConfig("模型设置文件过大".into()));
    }
    serde_json::from_slice(&bytes).map_err(|e| CompanionError::json(&path, e))
}

pub fn save_codex_settings(
    store: &ConfigStore,
    expected_revision: u64,
    mut settings: CodexSettingsDocument,
) -> Result<CodexSettingsDocument> {
    validate_codex_settings(&settings)?;
    let _lock = settings_lock(&store.data_dir())?;
    let current = read_codex_settings(store)?;
    if current.revision != expected_revision {
        return Err(CompanionError::InvalidConfig(
            "模型设置已在其他窗口更新，请重新加载后再保存".into(),
        ));
    }
    let config = store.load()?;
    for (id, models) in &settings.providers {
        let provider = config.providers.get(id).ok_or_else(|| {
            CompanionError::InvalidConfig(format!("服务商 {id} 已删除，请重新加载"))
        })?;
        if provider.kind != ProviderKind::OfficialCodex
            && models.values().any(|p| p.responses_lite.is_some())
        {
            return Err(CompanionError::InvalidConfig(
                "Responses Lite 仅支持官方 Codex 账号".into(),
            ));
        }
        if !provider_endpoint_is_chat_completions(&provider.base_url)
            && models.values().any(|p| p.chat_reasoning_field.is_some())
        {
            return Err(CompanionError::InvalidConfig(
                "Chat 推理字段策略仅适用于 Chat Completions 转换服务商".into(),
            ));
        }
        if provider_endpoint_is_chat_completions(&provider.base_url)
            && models
                .values()
                .any(|p| p.tool_mode.is_some() || p.responses_lite.is_some())
        {
            return Err(CompanionError::InvalidConfig(
                "Tool Mode 和 Lite 仅适用于原生 Responses 服务商".into(),
            ));
        }
    }
    settings.revision = current
        .revision
        .checked_add(1)
        .ok_or_else(|| CompanionError::InvalidConfig("模型设置版本已溢出".into()))?;
    write_json(&store.data_dir().join(SETTINGS_FILE), &settings)?;
    Ok(settings)
}

pub fn codex_settings_snapshot(
    store: &ConfigStore,
    codex_dir: &Path,
) -> Result<CodexSettingsSnapshot> {
    let mut settings = read_codex_settings(store)?;
    let config = store.load()?;
    // Reloading after a deleted provider must produce an editable document.
    settings
        .providers
        .retain(|id, _| config.providers.contains_key(id));
    let cached = super::model_catalog::load_cached_models(codex_dir);
    let models = cached
        .iter()
        .filter(|m| {
            m.get("slug")
                .and_then(Value::as_str)
                .is_some_and(codex_companion_core::is_gpt_text_model)
        })
        .map(|m| {
            let strings = |key: &str| {
                m.get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            };
            CodexSettingsModel {
                id: m["slug"].as_str().unwrap().into(),
                display_name: m["display_name"]
                    .as_str()
                    .unwrap_or(m["slug"].as_str().unwrap())
                    .into(),
                reasoning_efforts: m["supported_reasoning_levels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["effort"].as_str().map(str::to_string))
                    .collect(),
                service_tiers: m["service_tiers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["id"].as_str().map(str::to_string))
                    .collect(),
                input_modalities: strings("input_modalities"),
                context_window: m["context_window"].as_u64(),
                max_context_window: m["max_context_window"].as_u64(),
                auto_compact_token_limit: m["auto_compact_token_limit"].as_u64(),
                official_subagent_eligible: official_subagent_model_eligible(m),
            }
        })
        .collect::<Vec<_>>();
    let providers = config
        .providers
        .values()
        .map(|provider| {
            let mut ids: BTreeSet<String> = provider
                .model_map
                .keys()
                .chain(provider.model_map.values())
                .filter(|id| codex_companion_core::is_gpt_text_model(id))
                .cloned()
                .collect();
            if let Some(preferences) = settings.providers.get(&provider.id) {
                ids.extend(preferences.keys().cloned());
            }
            if provider.kind == ProviderKind::OfficialCodex {
                ids.extend(models.iter().map(|m| m.id.clone()));
            }
            CodexSettingsProvider {
                id: provider.id.clone(),
                name: provider.name.clone(),
                official: provider.kind == ProviderKind::OfficialCodex,
                native_responses: !provider_endpoint_is_chat_completions(&provider.base_url),
                models: ids.into_iter().collect(),
            }
        })
        .collect();
    Ok(CodexSettingsSnapshot {
        settings,
        providers,
        models,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Ownership {
    fields: BTreeMap<String, OwnedField>,
    files: BTreeMap<String, OwnedFile>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnedFile {
    written: String,
    previous: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnedField {
    before: Option<String>,
    written: Option<String>,
}

/// Projects opt-in preferences into a separate managed catalog and role files.
/// Each TOML field is restored only while it still matches our previous write.
pub fn apply_codex_settings(
    store: &ConfigStore,
    codex_dir: &Path,
    default_provider_id: Option<&str>,
) -> Result<CodexSettingsApplyReport> {
    let _lock = settings_lock(codex_dir)?;
    for relative in ["codex-companion", "codex-companion/agents"] {
        let path = codex_dir.join(relative);
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(CompanionError::InvalidConfig(format!(
                "受管目录 {relative} 是符号链接，未写入外部路径"
            )));
        }
    }
    let rollback = PreferencesFilesRollback::capture(codex_dir)?;
    let config_path = codex_dir.join("config.toml");
    let config_rollback = super::ConfigRollback::capture(&config_path)?;
    let state_path = super::companion_state_path(codex_dir);
    let state_rollback = super::ConfigRollback::capture(&state_path)?;
    match apply_settings_inner(store, codex_dir, default_provider_id) {
        Ok(report) => Ok(report),
        Err(error) => {
            let mut failures = Vec::new();
            for result in [
                rollback.restore(),
                config_rollback.restore(&config_path),
                state_rollback.restore(&state_path),
            ] {
                if let Err(failure) = result {
                    failures.push(failure.to_string());
                }
            }
            if failures.is_empty() {
                Err(error)
            } else {
                Err(CompanionError::InvalidConfig(format!(
                    "应用模型设置失败：{error}；回滚失败：{}",
                    failures.join("；")
                )))
            }
        }
    }
}

fn apply_settings_inner(
    store: &ConfigStore,
    codex_dir: &Path,
    default_provider_id: Option<&str>,
) -> Result<CodexSettingsApplyReport> {
    let settings = read_codex_settings(store)?;
    validate_codex_settings(&settings)?;
    let config = store.load()?;
    let provider = default_provider_id.and_then(|id| config.providers.get(id));
    let config_path = codex_dir.join("config.toml");
    let original = match fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(CompanionError::io(&config_path, e)),
    };
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|e| CompanionError::InvalidConfig(format!("Codex 配置无法解析：{e}")))?;
    let original_doc = doc.clone();
    let journal_path = codex_dir.join(JOURNAL_FILE);
    let mut ownership: Ownership = read_json_or_default(&journal_path)?;
    let mut report = CodexSettingsApplyReport::default();
    let mut desired = BTreeMap::<String, Item>::new();
    if let Some(tier) = default_provider_id
        .and_then(|id| config.relay.account_protection.providers.get(id))
        .and_then(|policy| policy.service_tier.as_deref())
        .filter(|tier| matches!(*tier, "default" | "priority" | "flex"))
    {
        desired.insert("model_service_tier".into(), value(tier));
    }

    let mut writes = BTreeMap::<String, Vec<u8>>::new();
    let cached = super::model_catalog::load_cached_models(codex_dir);
    let preferences = provider
        .and_then(|p| settings.providers.get(&p.id))
        .filter(|p| !p.is_empty());
    if let Some(preferences) = preferences {
        let current_pointer = doc.get("model_catalog_json").and_then(Item::as_str);
        let ours = current_pointer == Some(CATALOG_FILE)
            || current_pointer == codex_dir.join(CATALOG_FILE).to_str();
        let companion =
            current_pointer.is_some_and(|p| super::managed_model_catalog_pointer(codex_dir, p));
        if current_pointer.is_none() || ours || companion {
            let source_pointer = if ours {
                ownership
                    .fields
                    .get("model_catalog_json")
                    .and_then(|f| decode_item(f.before.as_deref()))
                    .and_then(|i| i.as_str().map(str::to_string))
            } else {
                current_pointer.map(str::to_string)
            };
            let mut catalog = source_pointer
                .as_deref()
                .filter(|p| super::managed_model_catalog_pointer(codex_dir, p))
                .and_then(|_| {
                    fs::read(super::model_catalog::managed_model_catalog_path(codex_dir)).ok()
                })
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .unwrap_or_else(|| serde_json::json!({"models":cached}));
            let entries = catalog
                .get_mut("models")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| CompanionError::InvalidConfig("模型目录缺少 models 数组".into()))?;
            entries.retain(|m| {
                m["slug"]
                    .as_str()
                    .is_some_and(codex_companion_core::is_gpt_text_model)
            });
            if provider.is_some_and(|p| p.kind != ProviderKind::OfficialCodex) {
                for entry in entries.iter_mut() {
                    entry["use_responses_lite"] = Value::Bool(false);
                }
            }
            for (model, prefs) in preferences {
                if !entries.iter().any(|m| m["slug"].as_str() == Some(model)) {
                    let bytes = super::model_catalog::build_model_catalog(
                        codex_dir,
                        std::slice::from_ref(model),
                    )?;
                    let generated: Value = serde_json::from_slice(&bytes)
                        .map_err(|e| CompanionError::InvalidConfig(e.to_string()))?;
                    if let Some(entry) = generated["models"].as_array().and_then(|v| v.first()) {
                        entries.push(entry.clone());
                    }
                }
                let source = cached.iter().find(|m| m["slug"].as_str() == Some(model));
                if let Some(entry) = entries
                    .iter_mut()
                    .find(|m| m["slug"].as_str() == Some(model))
                {
                    apply_codex_model_preferences(
                        entry,
                        prefs,
                        provider
                            .is_some_and(|p| !provider_endpoint_is_chat_completions(&p.base_url)),
                        source,
                    );
                }
            }
            writes.insert(CATALOG_FILE.into(), json_bytes(&catalog)?);
            desired.insert("model_catalog_json".into(), value(CATALOG_FILE));
            // A launch may have just regenerated Companion's base catalog pointer.
            if companion {
                ownership.fields.remove("model_catalog_json");
            }
        } else {
            report
                .warnings
                .push("保留用户的 model_catalog_json；模型偏好已保存，但未覆盖自定义目录".into());
        }
    }
    if settings.agents.enabled && provider.is_some_and(|p| p.kind == ProviderKind::OfficialCodex) {
        let eligible = |id: &str| {
            cached
                .iter()
                .find(|m| m["slug"].as_str() == Some(id))
                .filter(|m| official_subagent_model_eligible(m))
        };
        if let Some(model) = &settings.agents.default_model {
            if let Some(metadata) = eligible(model) {
                validate_model_effort(
                    metadata,
                    settings.agents.default_reasoning_effort.as_deref(),
                )?;
                desired.insert("agents.default_subagent_model".into(), value(model));
                if let Some(effort) = &settings.agents.default_reasoning_effort {
                    desired.insert(
                        "agents.default_subagent_reasoning_effort".into(),
                        value(effort),
                    );
                }
            } else {
                report.warnings.push(format!(
                    "子代理默认模型 {model} 未发布、不可用或已禁用子代理，未写入"
                ));
            }
        }
        for (name, role) in &settings.agents.roles {
            let Some(metadata) = eligible(&role.model) else {
                report.warnings.push(format!(
                    "子代理 {} 的模型 {} 当前不可用，已撤回受管角色",
                    name, role.model
                ));
                continue;
            };
            validate_model_effort(metadata, role.reasoning_effort.as_deref())?;
            let relative = format!("codex-companion/agents/{name}.toml");
            let mut role_doc = DocumentMut::new();
            role_doc["model"] = value(&role.model);
            if let Some(effort) = &role.reasoning_effort {
                role_doc["model_reasoning_effort"] = value(effort);
            }
            writes.insert(relative.clone(), role_doc.to_string().into_bytes());
            let mut entry = Table::new();
            entry["description"] = value(&role.description);
            entry["config_file"] = value(codex_dir.join(&relative).to_string_lossy().to_string());
            desired.insert(format!("agents.companion_{name}"), Item::Table(entry));
        }
    }
    let keys: BTreeSet<String> = ownership
        .fields
        .keys()
        .chain(desired.keys())
        .cloned()
        .collect();
    for key in keys {
        let current = encode_item(get_item(&doc, &key));
        let old = ownership.fields.get(&key).cloned();
        if old.as_ref().is_some_and(|owned| {
            !same_field(current.as_deref(), owned.written.as_deref())
                && !same_field(current.as_deref(), owned.before.as_deref())
        }) {
            report
                .warnings
                .push(format!("{key} 已由用户修改，保留该值"));
            continue;
        }
        if let Some(wanted) = desired.get(&key) {
            // Reserved role names are never adopted from unrelated user config.
            if old.is_none() && key.starts_with("agents.companion_") && current.is_some() {
                report.warnings.push(format!("{key} 已存在，保留用户角色"));
                continue;
            }
            let before = match old {
                Some(owned) => owned.before,
                None => current,
            };
            ownership.fields.insert(
                key.clone(),
                OwnedField {
                    before,
                    written: encode_item(Some(wanted)),
                },
            );
            put_item(&mut doc, &key, Some(wanted.clone()))?;
        } else if let Some(old) = old {
            put_item(&mut doc, &key, decode_item(old.before.as_deref()))?;
            // Keep a withdrawn marker to detect later external edits before reactivation.
            ownership.fields.insert(
                key,
                OwnedField {
                    before: old.before.clone(),
                    written: old.before,
                },
            );
        }
    }
    let changed_text = doc.to_string();
    // Record ownership before publishing. A retry accepts either pre-write or planned bytes.
    let mut planned_files = ownership.files.clone();
    for (relative, bytes) in &writes {
        let path = codex_dir.join(relative);
        let current_hash = if path.exists() {
            Some(super::hash_file(&path)?)
        } else {
            None
        };
        if current_hash.as_ref().is_some_and(|hash| {
            ownership
                .files
                .get(relative)
                .is_none_or(|owned| hash != &owned.written && Some(hash) != owned.previous.as_ref())
        }) {
            return Err(CompanionError::InvalidConfig(format!(
                "受管文件 {relative} 已在外部修改，未覆盖；请保留修改后移开该文件再应用"
            )));
        }
        planned_files.insert(
            relative.clone(),
            OwnedFile {
                written: hash_bytes(bytes),
                previous: current_hash,
            },
        );
    }
    ownership.files = planned_files;
    write_json(&journal_path, &ownership)?;
    for (relative, bytes) in writes {
        let path = codex_dir.join(relative);
        if fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
            ensure_parent(&path)?;
            atomic_write_private_file(&path, &bytes)?;
            report.changed = true;
        }
    }
    if changed_text != original {
        atomic_write_private_file(&config_path, changed_text.as_bytes())?;
        if let Some(mut marker) = super::load_companion_marker(codex_dir, &doc) {
            // Never adopt unrelated user edits into the installer's ownership.
            if super::marker_hash_matches(&original_doc, &marker) {
                marker.config_hash = Some(super::config_doc_hash(&doc));
                super::write_companion_state(codex_dir, &marker)?;
            }
        }
        report.changed = true;
    }
    report.restart_required = report.changed;
    Ok(report)
}

/// Included in the wider launch transaction so a later launch failure cannot leave
/// an ownership journal pointing at files from an installation that was rolled back.
#[derive(Debug, Clone)]
pub(crate) struct PreferencesFilesRollback {
    codex_dir: PathBuf,
    files: BTreeMap<PathBuf, super::ConfigRollback>,
}
impl PreferencesFilesRollback {
    pub(crate) fn capture(codex_dir: &Path) -> Result<Self> {
        let mut paths = preferences_files(codex_dir)?;
        paths.extend([codex_dir.join(CATALOG_FILE), codex_dir.join(JOURNAL_FILE)]);
        let files = paths
            .into_iter()
            .map(|path| super::ConfigRollback::capture(&path).map(|rollback| (path, rollback)))
            .collect::<Result<_>>()?;
        Ok(Self {
            codex_dir: codex_dir.to_path_buf(),
            files,
        })
    }
    pub(crate) fn restore(self) -> Result<()> {
        let current = preferences_files(&self.codex_dir)?;
        let ownership: Ownership = read_json_or_default(&self.codex_dir.join(JOURNAL_FILE))?;
        let mut errors = Vec::new();
        for path in current {
            if !self.files.contains_key(&path) {
                let relative = path
                    .strip_prefix(&self.codex_dir)
                    .ok()
                    .map(|path| path.to_string_lossy().replace('\\', "/"));
                let written = relative.as_deref().and_then(|key| ownership.files.get(key));
                if written.is_some_and(|owned| {
                    super::hash_file(&path).ok().as_deref() == Some(owned.written.as_str())
                }) {
                    if let Err(e) = fs::remove_file(&path) {
                        errors.push(e.to_string());
                    }
                }
            }
        }
        for (path, rollback) in self.files {
            if let Err(e) = rollback.restore(&path) {
                errors.push(e.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(CompanionError::InvalidConfig(errors.join("；")))
        }
    }
}
fn preferences_files(codex_dir: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    for relative in [CATALOG_FILE, JOURNAL_FILE] {
        let path = codex_dir.join(relative);
        if path.exists() {
            paths.insert(path);
        }
    }
    let directory = codex_dir.join("codex-companion/agents");
    if directory.is_dir() {
        for entry in fs::read_dir(&directory).map_err(|e| CompanionError::io(&directory, e))? {
            let entry = entry.map_err(|e| CompanionError::io(&directory, e))?;
            let path = entry.path();
            if path.extension().is_some_and(|v| v == "toml")
                && entry
                    .file_type()
                    .map_err(|e| CompanionError::io(&path, e))?
                    .is_file()
            {
                paths.insert(path);
            }
        }
    }
    Ok(paths)
}

fn validate_model_effort(model: &Value, effort: Option<&str>) -> Result<()> {
    if let Some(effort) = effort {
        if !model["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|v| v["effort"].as_str() == Some(effort))
        {
            return Err(CompanionError::InvalidConfig(format!(
                "{} 未声明推理强度 {effort}",
                model["slug"].as_str().unwrap_or("模型")
            )));
        }
    }
    Ok(())
}
fn settings_lock(dir: &Path) -> Result<File> {
    fs::create_dir_all(dir).map_err(|e| CompanionError::io(dir, e))?;
    let path = dir.join(".codex-model-settings.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| CompanionError::io(&path, e))?;
    file.lock().map_err(|e| CompanionError::io(&path, e))?;
    Ok(file)
}
fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| CompanionError::io(parent, e))?;
    }
    Ok(())
}
fn json_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|e| CompanionError::InvalidConfig(e.to_string()))
}
fn hash_bytes(bytes: &[u8]) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    ensure_parent(path)?;
    atomic_write_private_file(path, &json_bytes(value)?)
}
fn read_json_or_default<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| CompanionError::json(path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(CompanionError::io(path, e)),
    }
}
fn get_item<'a>(doc: &'a DocumentMut, path: &str) -> Option<&'a Item> {
    let mut parts = path.split('.');
    let mut item = doc.get(parts.next()?)?;
    for part in parts {
        item = item.get(part)?;
    }
    Some(item)
}
fn encode_item(item: Option<&Item>) -> Option<String> {
    item.map(|item| {
        let mut doc = DocumentMut::new();
        doc["owned"] = item.clone();
        doc.to_string()
    })
}
fn decode_item(text: Option<&str>) -> Option<Item> {
    text?.parse::<DocumentMut>().ok()?.get("owned").cloned()
}
fn same_field(left: Option<&str>, right: Option<&str>) -> bool {
    match (decode_item(left), decode_item(right)) {
        (None, None) => left.is_none() && right.is_none(),
        (Some(a), Some(b)) => item_semantic(&a) == item_semantic(&b),
        _ => false,
    }
}
fn item_semantic(item: &Item) -> Value {
    if let Some(value) = item.as_str() {
        return Value::String(value.into());
    }
    if let Some(table) = item.as_table_like() {
        return Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.into(), item_semantic(value)))
                .collect(),
        );
    }
    // Only managed scalar strings/tables are expected; other user value types
    // compare conservatively and are never silently replaced.
    serde_json::json!({"other_toml":item.to_string()})
}
fn put_item(doc: &mut DocumentMut, path: &str, item: Option<Item>) -> Result<()> {
    let mut parts = path.split('.');
    let first = parts.next().unwrap();
    if let Some(second) = parts.next() {
        if doc.get(first).is_none() {
            if item.is_none() {
                return Ok(());
            }
            doc[first] = Item::Table(Table::new());
        }
        let table = doc[first].as_table_mut().ok_or_else(|| {
            CompanionError::InvalidConfig(format!("{first} 不是可编辑表，已保留原配置"))
        })?;
        if let Some(item) = item {
            table[second] = item;
        } else {
            table.remove(second);
        }
        if table.is_empty() {
            doc.as_table_mut().remove(first);
        }
    } else if let Some(item) = item {
        doc[first] = item;
    } else {
        doc.as_table_mut().remove(first);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_companion_core::{
        CodexModelPreferences, CodexToolMode, CompanionConfig, ManagedAgentPreferences,
        ManagedAgentRole, ProviderConfig,
    };
    use serde_json::json;

    fn setup() -> (tempfile::TempDir, ConfigStore, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(temp.path().join("app/config.json"));
        let codex = temp.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        let mut config = CompanionConfig::default();
        for (id, kind, url) in [
            (
                "official",
                "official_codex",
                "https://chatgpt.com/backend-api/codex",
            ),
            ("relay", "openai_compatible", "https://example.test/v1"),
            (
                "chat",
                "openai_compatible",
                "https://example.test/v1/chat/completions",
            ),
        ] {
            let provider:ProviderConfig=serde_json::from_value(json!({"id":id,"name":id,"kind":kind,"baseUrl":url,"modelMap":{},"priority":1,"enabled":true})).unwrap();
            config.providers.insert(id.into(), provider);
        }
        store.save(&config).unwrap();
        fs::write(codex.join("models_cache.json"),json!({"models":[
            {"slug":"gpt-6.2-sol","display_name":"6.2 Sol","visibility":"list","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}],"input_modalities":["text","image"],"tool_mode":"code_mode_only","additional_speed_tiers":["fast"],"service_tiers":[{"id":"priority"}]},
            {"slug":"gpt-hidden","visibility":"hide"},{"slug":"gpt-image-2","visibility":"list"},{"slug":"gpt-disabled","visibility":"list","disable_subagents":true}
        ]}).to_string()).unwrap();
        (temp, store, codex)
    }
    fn settings() -> CodexSettingsDocument {
        CodexSettingsDocument {
            providers: BTreeMap::from([(
                "official".into(),
                BTreeMap::from([(
                    "gpt-6.2-sol".into(),
                    CodexModelPreferences {
                        tool_mode: Some(CodexToolMode::Direct),
                        fast: Some(true),
                        responses_lite: Some(true),
                        ..Default::default()
                    },
                )]),
            )]),
            agents: ManagedAgentPreferences {
                enabled: true,
                default_model: Some("gpt-6.2-sol".into()),
                default_reasoning_effort: Some("high".into()),
                roles: BTreeMap::from([(
                    "reviewer".into(),
                    ManagedAgentRole {
                        model: "gpt-6.2-sol".into(),
                        reasoning_effort: Some("low".into()),
                        description: "Review code".into(),
                    },
                )]),
            },
            ..Default::default()
        }
    }
    fn read_doc(codex: &Path) -> DocumentMut {
        fs::read_to_string(codex.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn account_service_tier_withdraws_and_preserves_external_changes() {
        let (_temp, store, codex) = setup();
        fs::write(codex.join("config.toml"), "model_service_tier = 'flex'\n").unwrap();
        store
            .update(|config| {
                config
                    .relay
                    .account_protection
                    .providers
                    .entry("official".into())
                    .or_default()
                    .service_tier = Some("priority".into());
                Ok(())
            })
            .unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert_eq!(
            read_doc(&codex)["model_service_tier"].as_str(),
            Some("priority")
        );
        apply_codex_settings(&store, &codex, Some("relay")).unwrap();
        assert_eq!(
            read_doc(&codex)["model_service_tier"].as_str(),
            Some("flex")
        );
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        let mut doc = read_doc(&codex);
        doc["model_service_tier"] = value("default");
        fs::write(codex.join("config.toml"), doc.to_string()).unwrap();
        let report = apply_codex_settings(&store, &codex, None).unwrap();
        assert_eq!(
            read_doc(&codex)["model_service_tier"].as_str(),
            Some("default")
        );
        assert!(!report.warnings.is_empty());
    }

    #[test]
    fn settings_save_is_revision_checked_and_request_reader_sees_updates() {
        let (_temp, store, _codex) = setup();
        let saved = save_codex_settings(&store, 0, settings()).unwrap();
        assert_eq!(saved.revision, 1);
        assert!(save_codex_settings(&store, 0, settings()).is_err());
        assert_eq!(read_codex_settings(&store).unwrap(), saved);
        assert_eq!(
            codex_companion_core::load_model_preferences(&store, "official", "gpt-6.2-sol")
                .unwrap()
                .unwrap()
                .tool_mode,
            Some(CodexToolMode::Direct)
        );
        assert!(
            codex_companion_core::load_model_preferences(&store, "relay", "gpt-6.2-sol")
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn official_agents_withdraw_restore_and_preserve_user_roles() {
        let (_temp, store, codex) = setup();
        fs::write(codex.join("config.toml"),"# keep\nmodel = 'gpt-user'\n[agents]\ndefault_subagent_model = 'gpt-user-agent'\n[agents.user]\ndescription = 'mine'\nconfig_file = 'user.toml'\n").unwrap();
        save_codex_settings(&store, 0, settings()).unwrap();
        let report = apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert!(report.changed);
        let doc = read_doc(&codex);
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("gpt-6.2-sol")
        );
        assert_eq!(doc["agents"]["user"]["description"].as_str(), Some("mine"));
        let role: DocumentMut =
            fs::read_to_string(codex.join("codex-companion/agents/reviewer.toml"))
                .unwrap()
                .parse()
                .unwrap();
        assert_eq!(role["model"].as_str(), Some("gpt-6.2-sol"));
        assert_eq!(role["model_reasoning_effort"].as_str(), Some("low"));
        apply_codex_settings(&store, &codex, Some("relay")).unwrap();
        let doc = read_doc(&codex);
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("gpt-user-agent")
        );
        assert!(doc["agents"].get("companion_reviewer").is_none());
        assert!(doc.get("model_catalog_json").is_none());
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert_eq!(
            read_doc(&codex)["agents"]["default_subagent_model"].as_str(),
            Some("gpt-6.2-sol")
        );
        let report = apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert!(!report.changed);
        let saved = read_codex_settings(&store).unwrap();
        save_codex_settings(&store, saved.revision, CodexSettingsDocument::default()).unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert_eq!(
            read_doc(&codex)["agents"]["default_subagent_model"].as_str(),
            Some("gpt-user-agent")
        );
        assert!(read_doc(&codex).get("model_catalog_json").is_none());
    }
    #[test]
    fn external_changes_to_managed_fields_and_unmanaged_catalog_win() {
        let (_temp, store, codex) = setup();
        save_codex_settings(&store, 0, settings()).unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        let mut doc = read_doc(&codex);
        doc["agents"]["default_subagent_model"] = value("gpt-user-new");
        doc["model_catalog_json"] = value("user.json");
        fs::write(codex.join("config.toml"), doc.to_string()).unwrap();
        let report = apply_codex_settings(&store, &codex, Some("relay")).unwrap();
        assert!(!report.warnings.is_empty());
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        let doc = read_doc(&codex);
        assert_eq!(
            doc["agents"]["default_subagent_model"].as_str(),
            Some("gpt-user-new")
        );
        assert_eq!(doc["model_catalog_json"].as_str(), Some("user.json"));
    }
    #[test]
    fn invalid_or_unpublished_agents_never_get_written() {
        let (_temp, store, codex) = setup();
        let mut prefs = settings();
        prefs.agents.default_model = Some("gpt-hidden".into());
        prefs.agents.roles.get_mut("reviewer").unwrap().model = "gpt-disabled".into();
        save_codex_settings(&store, 0, prefs).unwrap();
        let report = apply_codex_settings(&store, &codex, Some("official")).unwrap();
        assert_eq!(report.warnings.len(), 2);
        assert!(read_doc(&codex).get("agents").is_none());
        let snapshot = codex_settings_snapshot(&store, &codex).unwrap();
        assert!(!snapshot
            .models
            .iter()
            .any(|m| m.id.starts_with("gpt-image")));
        assert_eq!(
            snapshot
                .models
                .iter()
                .filter(|m| m.official_subagent_eligible)
                .count(),
            1
        );
    }
    #[test]
    fn native_catalog_keeps_image_capabilities_and_preferences_survive_regeneration() {
        let (_temp, store, codex) = setup();
        save_codex_settings(&store, 0, settings()).unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(codex.join(CATALOG_FILE)).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["tool_mode"], "direct");
        assert_eq!(
            catalog["models"][0]["input_modalities"],
            json!(["text", "image"])
        );
        assert_eq!(catalog["models"][0]["service_tiers"][0]["id"], "priority");
        assert_eq!(catalog["models"][0]["use_responses_lite"], true);
        let base = super::super::model_catalog::managed_model_catalog_path(&codex);
        fs::write(
            &base,
            json!({"models":[{"slug":"gpt-6.2-sol","tool_mode":"code_mode_only"}]}).to_string(),
        )
        .unwrap();
        let mut doc = read_doc(&codex);
        doc["model_catalog_json"] = value(base.to_string_lossy().to_string());
        fs::write(codex.join("config.toml"), doc.to_string()).unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(codex.join(CATALOG_FILE)).unwrap()).unwrap();
        assert_eq!(catalog["models"][0]["tool_mode"], "direct");
    }
    #[test]
    fn converted_provider_rejects_native_only_fields() {
        let (_temp, store, _codex) = setup();
        let mut prefs = settings();
        let models = prefs.providers.remove("official").unwrap();
        prefs.providers.insert("chat".into(), models);
        assert!(save_codex_settings(&store, 0, prefs).is_err());
        assert_eq!(read_codex_settings(&store).unwrap().revision, 0);
    }
    #[test]
    fn launch_rollback_restores_preferences_files_and_config_together() {
        let (_temp, store, codex) = setup();
        fs::write(codex.join("config.toml"), "model = 'gpt-user'\n").unwrap();
        let before = super::super::CodexInstallSnapshot::capture(&codex).unwrap();
        save_codex_settings(&store, 0, settings()).unwrap();
        apply_codex_settings(&store, &codex, Some("official")).unwrap();
        before.restore().unwrap();
        assert_eq!(
            fs::read_to_string(codex.join("config.toml")).unwrap(),
            "model = 'gpt-user'\n"
        );
        assert!(!codex.join(CATALOG_FILE).exists());
        assert!(!codex.join(JOURNAL_FILE).exists());
        assert!(!codex.join("codex-companion/agents/reviewer.toml").exists());
    }
    #[test]
    fn failed_apply_does_not_leave_partial_config_or_journal() {
        let (_temp, store, codex) = setup();
        fs::write(codex.join("config.toml"), "model = 'gpt-user'\n").unwrap();
        save_codex_settings(&store, 0, settings()).unwrap();
        fs::create_dir_all(codex.join("codex-companion/agents/reviewer.toml")).unwrap();
        assert!(apply_codex_settings(&store, &codex, Some("official")).is_err());
        assert!(!codex.join(JOURNAL_FILE).exists());
        assert!(!codex.join(CATALOG_FILE).exists());
        assert_eq!(
            fs::read_to_string(codex.join("config.toml")).unwrap(),
            "model = 'gpt-user'\n"
        );
    }
}
