mod history_index_repair;
mod launch_repair;
mod remote_profile;
pub use launch_repair::LaunchRepairProgress;
pub use remote_profile::remote_auth_payload;
mod codex_settings;
mod model_catalog;
pub use codex_settings::{
    apply_codex_settings, codex_settings_snapshot, read_codex_settings, save_codex_settings,
    CodexSettingsApplyReport, CodexSettingsSnapshot,
};
mod pricing;
mod repair_history;
mod session_reader;
mod sqlite_repair;
pub use history_index_repair::{repair_history_index, HistoryIndexRepairReport};
pub mod session_content;
mod session_index;
mod token_usage;

use chrono::Local;
use codex_companion_core::{
    atomic_write_private_file, default_codex_dir, official_access_token_from_auth_json,
    official_auth_mode_from_account, official_auth_mode_from_auth_json, provider_direct_auth_ref,
    provider_relay_auth_ref, CodexInstallStatus, CompanionError, OfficialAuthMode, ProviderConfig,
    ProviderKind, RelayConfig, RepairOptions, RepairOutcome, RepairPlan, Result,
    COMPANION_OFFICIAL_AUTH_MODE_FIELD, COMPANION_PROVIDER_ID, COMPANION_PROVIDER_NAME,
    COMPANION_RELAY_BEARER_TOKEN,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};
use walkdir::WalkDir;

use model_catalog::{
    build_model_catalog, managed_model_catalog_path, normalized_model_slugs,
    MANAGED_MODEL_CATALOG_FILENAME,
};

const CODEX_STATE_DB_FILENAME: &str = "state_5.sqlite";
const CODEX_OPENAI_PROVIDER_ID: &str = "openai";
const CODEX_API_KEY_AUTH_MODE: &str = "apikey";
const CODEX_CHATGPT_AUTH_MODE: &str = "chatgpt";
#[cfg(all(target_os = "macos", not(test)))]
const CODEX_KEYCHAIN_SERVICE: &str = "Codex Auth";
const COMPANION_MARKER_TABLE: &str = "codex_companion";
const COMPANION_MARKER_VERSION: i64 = 4;
const COMPANION_STATE_RELATIVE_PATH: &str = "backups/codex-companion/managed-state.json";
const REPAIR_BACKUP_RETENTION: usize = 2;
const REPAIR_BACKUP_MAX_BYTES: u64 = 256 * 1024 * 1024;
const REPAIR_ROLLBACK_FAILED_MARKER: &str = "rollback-failed.txt";

pub use pricing::{read_pricing_settings, save_pricing_settings};
pub use session_index::list_sessions_cached;
pub use session_index::list_sessions_filtered;
pub use token_usage::{
    collect_token_usage, collect_token_usage_cached, collect_token_usage_cached_in_range,
    collect_token_usage_cached_with_filters, rebuild_token_usage_cached_with_filters,
    token_usage_sync_status, TokenUsageDateRange, TokenUsageFilters,
};

pub fn companion_model_catalog_path(codex_dir: &Path) -> PathBuf {
    managed_model_catalog_path(codex_dir)
}

pub fn companion_managed_model_catalog_is_active(codex_dir: &Path) -> Result<bool> {
    let config_path = codex_dir.join("config.toml");
    if !config_path.is_file() {
        return Ok(false);
    }
    let config = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?
        .parse::<DocumentMut>()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
    let managed_pointer = config
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(|path| managed_model_catalog_pointer(codex_dir, path));
    if !managed_pointer {
        return Ok(false);
    }
    let Some(expected_hash) = load_companion_marker(codex_dir, &config)
        .and_then(|marker| marker.model_catalog_write_hash)
    else {
        return Ok(false);
    };
    let catalog_path = managed_model_catalog_path(codex_dir);
    if !catalog_path.exists() {
        return Ok(true);
    }
    if !catalog_path.is_file() {
        return Ok(false);
    }
    Ok(hash_file(&catalog_path)? == expected_hash)
}

pub fn companion_model_catalog_needs_refresh(
    codex_dir: &Path,
    requested_models: &[String],
) -> Result<bool> {
    // A failed discovery must not remove the last working model list.
    if requested_models.is_empty() {
        return Ok(false);
    }
    let config_path = codex_dir.join("config.toml");
    let config = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?
        .parse::<DocumentMut>()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
    if let Some(pointer) = config.get("model_catalog_json") {
        if !pointer
            .as_str()
            .is_some_and(|path| managed_model_catalog_pointer(codex_dir, path))
            || !companion_managed_model_catalog_is_active(codex_dir)?
        {
            return Ok(false);
        }
    } else {
        return Ok(true);
    }
    let path = managed_model_catalog_path(codex_dir);
    let Ok(current) = fs::read(&path) else {
        return Ok(true);
    };
    let models =
        normalized_model_slugs(requested_models, config.get("model").and_then(Item::as_str));
    Ok(current != build_model_catalog(codex_dir, &models)?)
}

pub fn relay_preserved_official_auth_is_ready(codex_dir: &Path) -> Result<bool> {
    let config_path = codex_dir.join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }

    let config = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?
        .parse::<DocumentMut>()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
    let marker = load_companion_marker(codex_dir, &config);
    let auth_path = codex_dir.join("auth.json");
    let native_auth_ready = auth_path.is_file()
        && read_json_value(&auth_path).ok().is_some_and(|auth| {
            official_auth_mode_from_auth_json(&auth) == Some(OfficialAuthMode::OAuth)
                && auth.get("auth_mode").and_then(Value::as_str) == Some(CODEX_CHATGPT_AUTH_MODE)
                && normalize_codex_oauth_auth(&auth).is_some()
        });
    let provider = config
        .get("model_providers")
        .and_then(Item::as_table)
        .and_then(|providers| providers.get(COMPANION_PROVIDER_ID))
        .and_then(Item::as_table);
    Ok(
        config.get("model_provider").and_then(Item::as_str) == Some(COMPANION_PROVIDER_ID)
            && provider
                .and_then(|provider| provider.get("requires_openai_auth"))
                .and_then(Item::as_bool)
                == Some(true)
            && provider
                .and_then(|provider| provider.get("experimental_bearer_token"))
                .and_then(Item::as_str)
                == Some(COMPANION_RELAY_BEARER_TOKEN)
            && (native_auth_ready
                || marker.as_ref().is_some_and(|marker| {
                    marker.auth_write_hash.is_none()
                        && marker.auth_write_snapshot.is_none()
                        && marker.official_auth_provider_id.is_none()
                })),
    )
}

pub fn relay_auth_has_legacy_mirror_ownership(codex_dir: &Path) -> Result<bool> {
    let config_path = codex_dir.join("config.toml");
    if !config_path.is_file() {
        return Ok(false);
    }
    let config = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?
        .parse::<DocumentMut>()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
    Ok(
        load_companion_marker(codex_dir, &config).is_some_and(|marker| {
            marker.install_kind.as_deref() == Some(CompanionInstallKind::Relay.as_str())
                && marker.target_provider.as_deref() == Some(COMPANION_PROVIDER_ID)
                && marker.auth_write_hash.is_some()
        }),
    )
}

#[derive(Debug, Clone, Default)]
struct SessionMetadata {
    cwd: Option<String>,
    rollout_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexOfficialAuthStatus {
    pub ready: bool,
    pub changed: bool,
    pub source_provider_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompanionRelayInstallOutcome {
    pub codex: CodexInstallStatus,
    pub official_auth: CodexOfficialAuthStatus,
    pub managed_model_catalog: bool,
}

pub fn install_companion_provider(
    codex_dir: Option<PathBuf>,
    relay: &RelayConfig,
) -> Result<CodexInstallStatus> {
    install_companion_provider_with_token_source(codex_dir, relay, None)
}

pub fn install_companion_provider_with_token_source(
    codex_dir: Option<PathBuf>,
    relay: &RelayConfig,
    token_source_override: Option<&str>,
) -> Result<CodexInstallStatus> {
    install_companion_provider_with_token_source_and_models(
        codex_dir,
        relay,
        token_source_override,
        &[],
    )
}

pub fn install_companion_provider_with_token_source_and_models(
    codex_dir: Option<PathBuf>,
    relay: &RelayConfig,
    token_source_override: Option<&str>,
    model_slugs: &[String],
) -> Result<CodexInstallStatus> {
    Ok(install_companion_provider_for_relay(
        codex_dir,
        relay,
        token_source_override,
        model_slugs,
        None,
        false,
    )?
    .codex)
}

pub fn install_companion_provider_for_relay(
    codex_dir: Option<PathBuf>,
    relay: &RelayConfig,
    token_source_override: Option<&str>,
    model_slugs: &[String],
    official_auth_provider: Option<&ProviderConfig>,
    preserve_official_auth: bool,
) -> Result<CompanionRelayInstallOutcome> {
    let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
    fs::create_dir_all(&codex_dir).map_err(|source| CompanionError::io(&codex_dir, source))?;
    let install_snapshot = CodexInstallSnapshot::capture(&codex_dir)?;
    let install_result = (|| -> Result<CompanionRelayInstallOutcome> {
        let config_path = codex_dir.join("config.toml");
        let current = if config_path.exists() {
            fs::read_to_string(&config_path)
                .map_err(|source| CompanionError::io(&config_path, source))?
        } else {
            String::new()
        };
        let mut doc = current.parse::<DocumentMut>().map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
        let model_settings_before_reactivation =
            managed_provider_is_no_longer_active(&codex_dir, &doc)
                .then(|| ModelSettingsSnapshot::capture(&doc));
        let managed_target_provider =
            load_companion_marker(&codex_dir, &doc).and_then(|marker| marker.target_provider);
        let auth_rollback = AuthRollback::capture(&codex_dir)?;
        let mut backup = prepare_config_write(&codex_dir, &config_path, &mut doc)?;
        let official_auth = if preserve_official_auth {
            prepare_relay_config_only_auth(&codex_dir, &mut doc, &mut backup)?
        } else {
            prepare_relay_official_codex_auth(&codex_dir, &mut backup, official_auth_provider)?
        };
        let auth_shape = detect_codex_auth_shape(&codex_dir)?;

        remove_previous_managed_provider_table(
            &mut doc,
            managed_target_provider.as_deref(),
            COMPANION_PROVIDER_ID,
        );
        doc["model_provider"] = value(COMPANION_PROVIDER_ID);
        if !preserve_official_auth && official_auth.ready {
            doc["cli_auth_credentials_store"] = value("file");
        }
        let provider_table = ensure_model_provider_table(&mut doc, COMPANION_PROVIDER_ID);
        provider_table["name"] = value(if preserve_official_auth {
            "OpenAI"
        } else {
            COMPANION_PROVIDER_NAME
        });
        provider_table["base_url"] = value(relay.base_url());
        provider_table["wire_api"] = value("responses");
        // Responses WebSocket transport is independent from Codex remote
        // control. Keep relay traffic on HTTP so mixed groups can fall back
        // between official and HTTP-only providers without changing protocol.
        provider_table["supports_websockets"] = value(false);
        if preserve_official_auth || official_auth.ready {
            provider_table["requires_openai_auth"] = value(true);
            provider_table["experimental_bearer_token"] = value(COMPANION_RELAY_BEARER_TOKEN);
        } else {
            provider_table["requires_openai_auth"] = Item::None;
            provider_table["experimental_bearer_token"] = Item::None;
        }
        if official_auth.ready {
            enable_codex_desktop_ultra(&mut doc);
        }
        let model_catalog_rollback = install_managed_model_catalog(
            &codex_dir,
            &mut doc,
            &mut backup,
            model_slugs,
            &auth_rollback,
            model_settings_before_reactivation,
        )?;
        let managed_model_catalog = backup.model_catalog_write_hash.is_some()
            && doc
                .get("model_catalog_json")
                .and_then(Item::as_str)
                .is_some_and(|path| managed_model_catalog_pointer(&codex_dir, path));
        let marker = companion_marker(
            &doc,
            &backup,
            CompanionInstallKind::Relay,
            COMPANION_PROVIDER_ID,
            token_source_override.unwrap_or_else(|| auth_shape.relay_token_source()),
        );

        write_config_and_state_with_auth_rollback(
            &config_path,
            &doc,
            &marker,
            &auth_rollback,
            &model_catalog_rollback,
            &codex_dir,
        )?;
        let mut codex = doctor(codex_dir.clone(), relay)?;
        codex.message = if preserve_official_auth {
            format!(
                "{}，auth.json 保持为 Codex 原生登录态，Companion 不接管写入",
                codex.message
            )
        } else if official_auth.ready {
            format!("{}，官方 ChatGPT OAuth 已纳入受管 auth.json", codex.message)
        } else {
            format!("{}，auth.json 未被本地代理写入", codex.message)
        };
        Ok(CompanionRelayInstallOutcome {
            codex,
            official_auth,
            managed_model_catalog,
        })
    })();

    match install_result {
        Ok(outcome) => Ok(outcome),
        Err(error) => match install_snapshot.restore() {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(CompanionError::InvalidConfig(format!(
                "安装 Codex 本地代理失败: {error}；恢复安装前状态也失败: {rollback_error}"
            ))),
        },
    }
}

pub fn install_direct_provider(
    codex_dir: Option<PathBuf>,
    provider: &ProviderConfig,
) -> Result<CodexInstallStatus> {
    install_direct_provider_with_options(codex_dir, provider, DirectInstallOptions::default())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DirectInstallOptions {
    pub preserve_official_codex_auth: bool,
}

pub fn install_direct_provider_with_options(
    codex_dir: Option<PathBuf>,
    provider: &ProviderConfig,
    options: DirectInstallOptions,
) -> Result<CodexInstallStatus> {
    if provider
        .account
        .as_ref()
        .and_then(|account| account.auth_mode.as_deref())
        == Some("azure_api_key")
    {
        return Err(CompanionError::InvalidConfig(
            "Azure 部署映射需要 Companion 本地代理；请选择本地代理启动，不支持直连".into(),
        ));
    }
    let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
    let direct_auth = resolve_direct_auth(provider)?;
    fs::create_dir_all(&codex_dir).map_err(|source| CompanionError::io(&codex_dir, source))?;
    let config_path = codex_dir.join("config.toml");
    let current = if config_path.exists() {
        fs::read_to_string(&config_path)
            .map_err(|source| CompanionError::io(&config_path, source))?
    } else {
        String::new()
    };
    let mut doc = current.parse::<DocumentMut>().map_err(|source| {
        CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
    })?;
    let model_settings_before_reactivation = managed_provider_is_no_longer_active(&codex_dir, &doc)
        .then(|| ModelSettingsSnapshot::capture(&doc));
    let managed_target_provider =
        load_companion_marker(&codex_dir, &doc).and_then(|marker| marker.target_provider);
    let auth_rollback = AuthRollback::capture(&codex_dir)?;
    let mut backup = prepare_config_write(&codex_dir, &config_path, &mut doc)?;
    let auth_shape_before = detect_codex_auth_shape(&codex_dir)?;
    let mut token_source = direct_auth.token_source();
    let preserve_api_key_in_config = options.preserve_official_codex_auth
        && !matches!(provider.kind, ProviderKind::OfficialCodex)
        && matches!(&direct_auth, DirectAuthMaterial::ApiKey(_));
    let direct_writes_auth = direct_auth.writes_auth_json() && !preserve_api_key_in_config;
    let mut restored_prior_auth_write = false;

    let mut effective_model_provider = provider.id.clone();
    let mut keychain_warning = None;
    if matches!(provider.kind, ProviderKind::OfficialCodex) {
        let auth = match direct_auth {
            DirectAuthMaterial::CodexOAuth(auth) | DirectAuthMaterial::OfficialPat(auth) => auth,
            _ => {
                return Err(CompanionError::InvalidConfig(format!(
                    "官方 Codex 账号 {} 缺少可直连的 access_token",
                    provider.name
                )));
            }
        };
        write_official_codex_config(&mut doc, managed_target_provider.as_deref());
        restore_prior_auth_write_if_managed(&mut backup, &codex_dir)?;
        ensure_auth_backup(&mut backup, &codex_dir)?;
        write_codex_auth_json(&codex_dir, &auth)?;
        record_auth_write(&mut backup, &codex_dir)?;
        if let Err(error) = write_codex_keychain_to_dir(&codex_dir, &auth) {
            keychain_warning = Some(format!(
                "；Keychain 写入失败，若 Codex Desktop 仍要求登录，请检查 macOS 钥匙串权限: {error}"
            ));
        }
        effective_model_provider = CODEX_OPENAI_PROVIDER_ID.to_string();
    } else {
        remove_previous_managed_provider_table(
            &mut doc,
            managed_target_provider.as_deref(),
            &provider.id,
        );
        doc["model_provider"] = value(&provider.id);
        let provider_table = ensure_model_provider_table(&mut doc, &provider.id);
        provider_table["name"] = value(&provider.name);
        provider_table["base_url"] = value(&provider.base_url);
        provider_table["wire_api"] = value("responses");
        provider_table["requires_openai_auth"] = value(true);
        // Keep Codex App capabilities (remote control and official plugins)
        // available while the request endpoint is routed through Companion.
        provider_table["supports_websockets"] = value(true);
        provider_table["api_key_env_var"] = Item::None;

        match direct_auth {
            DirectAuthMaterial::EnvKey(env_var) => {
                restored_prior_auth_write =
                    finish_prior_auth_write_for_config_only(&mut backup, &codex_dir)?;
                token_source = format!("environment variable {env_var}");
                provider_table["env_key"] = value(env_var);
                provider_table["experimental_bearer_token"] = Item::None;
            }
            DirectAuthMaterial::ApiKey(api_key) => {
                provider_table["env_key"] = Item::None;
                if preserve_api_key_in_config {
                    restored_prior_auth_write =
                        finish_prior_auth_write_for_config_only(&mut backup, &codex_dir)?;
                    provider_table["experimental_bearer_token"] = value(api_key);
                    token_source = "provider-scoped experimental_bearer_token in Codex config.toml; official ChatGPT OAuth auth.json preserved"
                        .to_string();
                } else {
                    provider_table["experimental_bearer_token"] = Item::None;
                    restore_prior_auth_write_if_managed(&mut backup, &codex_dir)?;
                    ensure_auth_backup(&mut backup, &codex_dir)?;
                    write_codex_openai_api_key(&codex_dir, &api_key)?;
                    record_auth_write(&mut backup, &codex_dir)?;
                }
            }
            DirectAuthMaterial::CodexOAuth(auth) | DirectAuthMaterial::OfficialPat(auth) => {
                provider_table["env_key"] = Item::None;
                provider_table["experimental_bearer_token"] = Item::None;
                restore_prior_auth_write_if_managed(&mut backup, &codex_dir)?;
                ensure_auth_backup(&mut backup, &codex_dir)?;
                write_codex_auth_json(&codex_dir, &auth)?;
                record_auth_write(&mut backup, &codex_dir)?;
            }
            DirectAuthMaterial::None => {
                restored_prior_auth_write =
                    finish_prior_auth_write_for_config_only(&mut backup, &codex_dir)?;
                provider_table["env_key"] = Item::None;
                provider_table["experimental_bearer_token"] = Item::None;
            }
        }
    }
    if !direct_writes_auth && restored_prior_auth_write {
        token_source.push_str("; any prior Companion auth.json write was restored first");
    }
    if preserve_api_key_in_config && detect_codex_auth_shape(&codex_dir)?.has_official_oauth() {
        enable_codex_desktop_ultra(&mut doc);
    }
    let direct_model_slugs = provider
        .model_map
        .keys()
        .filter(|model| model.as_str() != "default")
        .cloned()
        .collect::<Vec<_>>();
    let model_catalog_rollback = install_managed_model_catalog(
        &codex_dir,
        &mut doc,
        &mut backup,
        &direct_model_slugs,
        &auth_rollback,
        model_settings_before_reactivation,
    )?;
    // A direct installation must not leave a Relay-era OAuth mirror binding
    // behind. The next Relay activation establishes a fresh, verified source.
    backup.official_auth_provider_id = None;
    let marker = companion_marker(
        &doc,
        &backup,
        CompanionInstallKind::Direct,
        &effective_model_provider,
        &token_source,
    );

    write_config_and_state_with_auth_rollback(
        &config_path,
        &doc,
        &marker,
        &auth_rollback,
        &model_catalog_rollback,
        &codex_dir,
    )?;
    let auth_shape_after = detect_codex_auth_shape(&codex_dir)?;
    let auth_warning = direct_auth_warning(&auth_shape_before, &auth_shape_after, &token_source);
    let mut message = format!(
        "Codex 已直连 provider: {}；Token source: {}{}",
        provider.name, token_source, auth_warning
    );
    if let Some(warning) = keychain_warning {
        message.push_str(&warning);
    }
    Ok(CodexInstallStatus {
        codex_dir,
        config_path,
        installed: true,
        model_provider: Some(effective_model_provider),
        companion_base_url: provider.base_url.clone(),
        message,
    })
}

enum DirectAuthMaterial {
    EnvKey(String),
    ApiKey(String),
    CodexOAuth(Value),
    OfficialPat(Value),
    None,
}

impl DirectAuthMaterial {
    fn token_source(&self) -> String {
        match self {
            DirectAuthMaterial::EnvKey(env_var) => format!("environment variable {env_var}"),
            DirectAuthMaterial::ApiKey(_) => "API key file copied into Codex auth.json".to_string(),
            DirectAuthMaterial::CodexOAuth(_) => {
                "official Codex OAuth auth file merged into Codex auth.json".to_string()
            }
            DirectAuthMaterial::OfficialPat(_) => {
                "official Codex personal access token merged into Codex auth.json".to_string()
            }
            DirectAuthMaterial::None => {
                "existing Codex auth.json or Codex default auth resolution".to_string()
            }
        }
    }

    fn writes_auth_json(&self) -> bool {
        matches!(
            self,
            DirectAuthMaterial::ApiKey(_)
                | DirectAuthMaterial::CodexOAuth(_)
                | DirectAuthMaterial::OfficialPat(_)
        )
    }
}

fn resolve_direct_auth(provider: &ProviderConfig) -> Result<DirectAuthMaterial> {
    let Some(auth_ref) = provider_direct_auth_ref(provider)
        .map(str::trim)
        .filter(|auth_ref| !auth_ref.is_empty())
    else {
        return Ok(DirectAuthMaterial::None);
    };
    if let Some(env_var) = auth_ref
        .strip_prefix("env:")
        .map(str::trim)
        .filter(|env_var| !env_var.is_empty())
    {
        if provider.kind == ProviderKind::OfficialCodex {
            return resolve_official_env_auth(provider, env_var);
        }
        return Ok(DirectAuthMaterial::EnvKey(env_var.to_string()));
    }
    if let Some(path) = auth_ref.strip_prefix("file:") {
        let path = PathBuf::from(path);
        let text = fs::read_to_string(&path).map_err(|source| CompanionError::io(&path, source))?;
        let value = serde_json::from_str::<Value>(&text).map_err(|source| {
            CompanionError::InvalidConfig(format!(
                "解析 provider auth 文件失败 {}: {source}",
                path.display()
            ))
        })?;
        if matches!(provider.kind, ProviderKind::OfficialCodex) {
            let mode = official_auth_mode_from_auth_json(&value)
                .or_else(|| official_auth_mode_from_account(provider))
                .unwrap_or(OfficialAuthMode::OAuth);
            if mode == OfficialAuthMode::AgentIdentity {
                return Err(CompanionError::InvalidConfig(format!(
                    "官方 Codex Agent Identity 账号仅能通过本地代理连接: {}",
                    path.display()
                )));
            }
            let auth = normalize_codex_auth(&value, mode).ok_or_else(|| {
                CompanionError::InvalidConfig(format!(
                    "官方 Codex 账号 auth 文件缺少 access_token: {}",
                    path.display()
                ))
            })?;
            return Ok(match mode {
                OfficialAuthMode::OAuth => DirectAuthMaterial::CodexOAuth(auth),
                OfficialAuthMode::Pat => DirectAuthMaterial::OfficialPat(auth),
                OfficialAuthMode::AgentIdentity => unreachable!("handled above"),
            });
        }
        let api_key = pick_json_string(
            &value,
            &[
                &["OPENAI_API_KEY"],
                &["api_key"],
                &["openai_api_key"],
                &["credentials", "api_key"],
                &["tokens", "api_key"],
            ],
        )
        .ok_or_else(|| {
            CompanionError::InvalidConfig(format!(
                "API Key auth 文件缺少 OPENAI_API_KEY/api_key: {}",
                path.display()
            ))
        })?;
        return Ok(DirectAuthMaterial::ApiKey(api_key));
    }
    Ok(DirectAuthMaterial::None)
}

fn resolve_official_env_auth(
    provider: &ProviderConfig,
    env_var: &str,
) -> Result<DirectAuthMaterial> {
    let mode = official_auth_mode_from_account(provider).unwrap_or(OfficialAuthMode::OAuth);
    match mode {
        OfficialAuthMode::OAuth => Err(CompanionError::InvalidConfig(format!(
            "官方 Codex OAuth 账号需要可刷新的 file: auth_ref，不能直接使用环境变量 {env_var}"
        ))),
        OfficialAuthMode::AgentIdentity => Err(CompanionError::InvalidConfig(format!(
            "官方 Codex Agent Identity 账号仅能通过本地代理连接，不能直接使用环境变量 {env_var}"
        ))),
        OfficialAuthMode::Pat => {
            let access_token = std::env::var(env_var).map_err(|_| {
                CompanionError::InvalidConfig(format!(
                    "官方 Codex PAT 环境变量 {env_var} 未设置，无法直连"
                ))
            })?;
            let access_token = access_token.trim();
            if access_token.is_empty() {
                return Err(CompanionError::InvalidConfig(format!(
                    "官方 Codex PAT 环境变量 {env_var} 为空，无法直连"
                )));
            }
            let mut source = serde_json::Map::new();
            source.insert(
                "auth_mode".to_string(),
                Value::String(OfficialAuthMode::Pat.as_str().to_string()),
            );
            source.insert(
                "personal_access_token".to_string(),
                Value::String(access_token.to_string()),
            );
            if let Some(account_id) = provider
                .account
                .as_ref()
                .and_then(|account| account.account_id.as_deref())
                .map(str::trim)
                .filter(|account_id| !account_id.is_empty())
            {
                source.insert(
                    "chatgpt_account_id".to_string(),
                    Value::String(account_id.to_string()),
                );
            }
            let auth = normalize_codex_auth(&Value::Object(source), OfficialAuthMode::Pat)
                .expect("non-empty personal access token normalizes into Codex auth");
            Ok(DirectAuthMaterial::OfficialPat(auth))
        }
    }
}

pub fn official_codex_auth_is_resolvable(provider: &ProviderConfig) -> bool {
    matches!(provider.kind, ProviderKind::OfficialCodex)
        && matches!(
            resolve_direct_auth(provider),
            Ok(DirectAuthMaterial::CodexOAuth(_) | DirectAuthMaterial::OfficialPat(_))
        )
}

pub fn official_codex_oauth_is_resolvable(provider: &ProviderConfig) -> bool {
    matches!(provider.kind, ProviderKind::OfficialCodex)
        && matches!(
            resolve_direct_auth(provider),
            Ok(DirectAuthMaterial::CodexOAuth(_))
        )
}

fn normalize_codex_oauth_auth(value: &Value) -> Option<Value> {
    normalize_codex_auth(value, OfficialAuthMode::OAuth)
}

fn normalize_codex_auth(value: &Value, mode: OfficialAuthMode) -> Option<Value> {
    let null = Value::Null;
    let candidate = oauth_account_candidate(value);
    let tokens_source = candidate
        .get("tokens")
        .or_else(|| value.get("tokens"))
        .unwrap_or(&null);
    let credentials_source = candidate
        .get("credentials")
        .or_else(|| value.get("credentials"))
        .unwrap_or(&null);
    let extra_source = candidate
        .get("extra")
        .or_else(|| value.get("extra"))
        .unwrap_or(&null);
    let auth_source = value.get("auth").unwrap_or(&null);
    let sources = [
        tokens_source,
        credentials_source,
        extra_source,
        auth_source,
        candidate,
        value,
    ];

    let access_token = official_access_token_from_auth_json(value, Some(mode));
    let (id_token, session_token, refresh_token, expires_at, expired, last_refresh) = if mode
        == OfficialAuthMode::Pat
    {
        // A PAT must never inherit stale OAuth state from a mixed export.
        // Besides making its lifecycle misleading, those fields can cause
        // a later import to route the account through the OAuth refresher.
        (None, None, None, None, None, None)
    } else {
        let id_token = pick_first_json_string(
            &sources,
            &[
                &["id_token"],
                &["idToken"],
                &["credentials", "id_token"],
                &["tokens", "id_token"],
            ],
        );
        let session_token = pick_first_json_string(
            &sources,
            &[
                &["session_token"],
                &["sessionToken"],
                &["credentials", "session_token"],
                &["tokens", "session_token"],
            ],
        );
        let refresh_token = pick_first_json_string(
            &sources,
            &[
                &["refresh_token"],
                &["refreshToken"],
                &["credentials", "refresh_token"],
                &["tokens", "refresh_token"],
            ],
        );
        let source_expired = pick_first_json_value(
            &sources,
            &[
                &["expired"],
                &["tokens", "expired"],
                &["credentials", "expired"],
            ],
        );
        // Some legacy exports overloaded `expired` with an expiry timestamp.
        // Preserve a real timestamp as `expires_at`, but only retain an actual
        // boolean under `expired` so the OAuth refresher can distinguish the two.
        let expires_at = pick_first_json_value(
            &sources,
            &[
                &["expires_at"],
                &["expiresAt"],
                &["tokens", "expires_at"],
                &["tokens", "expiresAt"],
                &["credentials", "expires_at"],
                &["credentials", "expiresAt"],
            ],
        )
        .or_else(|| {
            source_expired
                .as_ref()
                .filter(|value| is_timestamp_value(value))
                .cloned()
        });
        let expired = source_expired.filter(Value::is_boolean);
        let last_refresh = pick_first_json_string(&sources, &[&["last_refresh"], &["lastRefresh"]]);
        (
            id_token,
            session_token,
            refresh_token,
            expires_at,
            expired,
            last_refresh,
        )
    };
    access_token.as_ref()?;

    let mut tokens = if mode == OfficialAuthMode::Pat {
        serde_json::Map::new()
    } else {
        tokens_source
            .as_object()
            .cloned()
            .unwrap_or_else(serde_json::Map::new)
    };
    insert_optional_json_string(&mut tokens, "access_token", access_token);
    insert_optional_json_string(&mut tokens, "id_token", id_token);
    insert_optional_json_string(&mut tokens, "session_token", session_token);
    insert_optional_json_string(&mut tokens, "refresh_token", refresh_token);

    let account_id = pick_first_json_string(
        &sources,
        &[
            &["chatgpt_account_id"],
            &["account_id"],
            &["accountId"],
            &["workspace_id"],
            &["credentials", "chatgpt_account_id"],
            &["tokens", "chatgpt_account_id"],
        ],
    );
    insert_optional_json_string(&mut tokens, "account_id", account_id.clone());
    insert_optional_json_string(&mut tokens, "chatgpt_account_id", account_id);
    insert_optional_json_string(
        &mut tokens,
        "email",
        pick_first_json_string(
            &sources,
            &[
                &["email"],
                &["name"],
                &["credentials", "email"],
                &["tokens", "email"],
            ],
        ),
    );
    insert_optional_json_value(&mut tokens, "expires_at", expires_at.clone());
    insert_optional_json_value(&mut tokens, "expired", expired.clone());
    insert_optional_json_string(
        &mut tokens,
        "name",
        pick_first_json_string(
            &sources,
            &[
                &["name"],
                &["display_name"],
                &["displayName"],
                &["tokens", "name"],
            ],
        ),
    );
    insert_optional_json_string(
        &mut tokens,
        "plan_type",
        pick_first_json_string(
            &sources,
            &[
                &["plan_type"],
                &["planType"],
                &["chatgpt_plan_type"],
                &["credentials", "plan_type"],
                &["tokens", "plan_type"],
            ],
        ),
    );

    let mut auth = serde_json::Map::new();
    auth.insert(
        "auth_mode".to_string(),
        Value::String(CODEX_CHATGPT_AUTH_MODE.to_string()),
    );
    if mode == OfficialAuthMode::Pat {
        auth.insert(
            COMPANION_OFFICIAL_AUTH_MODE_FIELD.to_string(),
            Value::String(OfficialAuthMode::Pat.as_str().to_string()),
        );
    }
    auth.insert("OPENAI_API_KEY".to_string(), Value::Null);
    auth.insert("tokens".to_string(), Value::Object(tokens));
    insert_optional_json_value(&mut auth, "expires_at", expires_at);
    insert_optional_json_value(&mut auth, "expired", expired);
    insert_optional_json_string(&mut auth, "last_refresh", last_refresh);
    Some(Value::Object(auth))
}

fn resolve_official_codex_auth(
    codex_dir: &Path,
    source_provider: Option<&ProviderConfig>,
) -> Result<Option<(Value, Option<String>)>> {
    fs::create_dir_all(codex_dir).map_err(|source| CompanionError::io(codex_dir, source))?;
    let auth_path = codex_dir.join("auth.json");
    let current = if auth_path.exists() {
        Some(read_json_value(&auth_path)?)
    } else {
        None
    };
    let normalized_current = current.as_ref().and_then(|auth| {
        (official_auth_mode_from_auth_json(auth) == Some(OfficialAuthMode::OAuth))
            .then(|| normalize_codex_oauth_auth(auth))
            .flatten()
    });
    let current_is_pure_chatgpt = current.as_ref().is_some_and(|auth| {
        classify_codex_auth_shape(auth) == CodexAuthShape::OfficialOAuth
            && official_auth_mode_from_auth_json(auth) == Some(OfficialAuthMode::OAuth)
            && auth.get("auth_mode").and_then(Value::as_str) == Some(CODEX_CHATGPT_AUTH_MODE)
            && normalized_current.is_some()
    });

    // Relay changes model routing, not the desktop login identity. Prefer the
    // live session: a saved provider snapshot may contain an already rotated
    // refresh token, and overwriting it breaks remote-control authentication.
    let (material, source_provider_id) = if current_is_pure_chatgpt {
        (current.clone().expect("current auth checked above"), None)
    } else if let Some(material) = normalized_current {
        (material, None)
    } else if let Some(provider) = source_provider {
        if !matches!(provider.kind, ProviderKind::OfficialCodex) {
            return Err(CompanionError::InvalidConfig(format!(
                "provider {} 不是官方 Codex OAuth 账号",
                provider.id
            )));
        }
        let DirectAuthMaterial::CodexOAuth(material) = resolve_direct_auth(provider)? else {
            return Err(CompanionError::InvalidConfig(format!(
                "官方 Codex 账号 {} 缺少可恢复的 OAuth access_token",
                provider.name
            )));
        };
        (material, Some(provider.id.clone()))
    } else {
        return Ok(None);
    };

    Ok(Some((material, source_provider_id)))
}

fn prepare_relay_official_codex_auth(
    codex_dir: &Path,
    backup: &mut ManagedConfigBackup,
    source_provider: Option<&ProviderConfig>,
) -> Result<CodexOfficialAuthStatus> {
    let mut resolved = resolve_official_codex_auth(codex_dir, source_provider)?;
    if resolved.is_none() && backup.auth_write_hash.is_some() {
        restore_prior_auth_write_if_managed(backup, codex_dir)?;
        resolved = resolve_official_codex_auth(codex_dir, source_provider)?;
    }
    let Some((material, source_provider_id)) = resolved else {
        finish_prior_auth_write_for_config_only(backup, codex_dir)?;
        backup.official_auth_provider_id = None;
        return Ok(CodexOfficialAuthStatus::default());
    };

    let auth_path = codex_dir.join("auth.json");
    let current = if auth_path.exists() {
        Some(read_json_value(&auth_path)?)
    } else {
        None
    };
    let retained_source_provider_id =
        if source_provider_id.is_none() && managed_auth_write_matches(backup, codex_dir)? {
            backup.official_auth_provider_id.clone()
        } else {
            None
        };
    let source_provider_id = source_provider_id.or(retained_source_provider_id);
    let changed = current.as_ref() != Some(&material);
    ensure_auth_backup(backup, codex_dir)?;
    if changed {
        write_optional_json(&auth_path, Some(&material))?;
    }
    record_auth_write(backup, codex_dir)?;
    backup.official_auth_provider_id = source_provider_id.clone();

    Ok(CodexOfficialAuthStatus {
        ready: true,
        changed,
        source_provider_id,
    })
}

fn managed_auth_write_matches(backup: &ManagedConfigBackup, codex_dir: &Path) -> Result<bool> {
    let Some(expected_hash) = backup.auth_write_hash.as_deref() else {
        return Ok(false);
    };
    managed_auth_matches(
        codex_dir,
        expected_hash,
        backup.auth_write_snapshot.as_deref(),
    )
}

fn managed_auth_matches(
    codex_dir: &Path,
    expected_hash: &str,
    auth_write_snapshot: Option<&str>,
) -> Result<bool> {
    let auth_path = codex_dir.join("auth.json");
    let Some(auth_path) = canonical_existing_path_within_codex_dir(codex_dir, &auth_path)
        .filter(|path| path.is_file())
    else {
        return Ok(false);
    };
    if hash_file(&auth_path)? == expected_hash {
        return Ok(true);
    }
    let Some(snapshot_path) = auth_write_snapshot
        .map(|path| resolve_codex_relative(codex_dir, path))
        .and_then(|path| canonical_existing_path_within_codex_dir(codex_dir, &path))
        .filter(|path| path.is_file())
    else {
        return Ok(false);
    };
    if hash_file(&snapshot_path)? != expected_hash {
        return Ok(false);
    }
    let (Ok(mut current), Ok(mut managed)) =
        (read_json_value(&auth_path), read_json_value(&snapshot_path))
    else {
        return Ok(false);
    };
    // CLI 0.172 adds these bookkeeping fields without changing the login.
    // Every other value, including all credentials and account IDs, must match.
    for auth in [&mut current, &mut managed] {
        if let Some(tokens) = auth.get_mut("tokens").and_then(Value::as_object_mut) {
            tokens.remove("login_owner_id");
            tokens.remove("oauth_provenance");
        }
    }
    Ok(current.is_object() && current == managed)
}

fn prepare_relay_config_only_auth(
    codex_dir: &Path,
    doc: &mut DocumentMut,
    backup: &mut ManagedConfigBackup,
) -> Result<CodexOfficialAuthStatus> {
    let had_managed_auth = backup.auth_write_hash.is_some();
    let changed = finish_prior_auth_write_for_config_only(backup, codex_dir)?;
    if had_managed_auth {
        restore_managed_cli_auth_store(doc, codex_dir, backup.config_backup.as_deref());
    }
    backup.official_auth_provider_id = None;

    Ok(CodexOfficialAuthStatus {
        ready: codex_auth_has_official_credentials(codex_dir)?,
        changed,
        source_provider_id: None,
    })
}

fn restore_managed_cli_auth_store(
    doc: &mut DocumentMut,
    codex_dir: &Path,
    config_backup: Option<&str>,
) {
    if doc.get("cli_auth_credentials_store").and_then(Item::as_str) != Some("file") {
        return;
    }
    let original = read_config_backup_doc(codex_dir, config_backup)
        .and_then(|original| original.get("cli_auth_credentials_store").cloned());
    if let Some(original) = original {
        doc["cli_auth_credentials_store"] = original;
    } else {
        doc.as_table_mut().remove("cli_auth_credentials_store");
    }
}

fn write_official_codex_config(doc: &mut DocumentMut, managed_target_provider: Option<&str>) {
    doc["openai_base_url"] = Item::None;
    doc["model_provider"] = value(CODEX_OPENAI_PROVIDER_ID);
    remove_previous_managed_provider_table(doc, managed_target_provider, CODEX_OPENAI_PROVIDER_ID);
}

fn ensure_model_provider_table<'a>(doc: &'a mut DocumentMut, provider_id: &str) -> &'a mut Table {
    if doc
        .get("model_providers")
        .and_then(Item::as_table)
        .is_none()
    {
        let inline_entries = doc
            .get("model_providers")
            .and_then(Item::as_inline_table)
            .map(|inline| {
                inline
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut providers = Table::new();
        for (key, value) in inline_entries {
            if let Some(inline_provider) = value.as_inline_table() {
                let mut provider = Table::new();
                for (field, field_value) in inline_provider.iter() {
                    provider.insert(field, Item::Value(field_value.clone()));
                }
                providers.insert(&key, Item::Table(provider));
            } else {
                providers.insert(&key, Item::Value(value));
            }
        }
        doc["model_providers"] = Item::Table(providers);
    }
    let providers = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_mut)
        .expect("model_providers was initialized as a table");
    if providers
        .get(provider_id)
        .and_then(Item::as_table)
        .is_none()
    {
        let inline_values = providers
            .get(provider_id)
            .and_then(Item::as_inline_table)
            .map(|inline| {
                inline
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut table = Table::new();
        for (key, value) in inline_values {
            table.insert(&key, Item::Value(value));
        }
        providers.insert(provider_id, Item::Table(table));
    }
    providers
        .get_mut(provider_id)
        .and_then(Item::as_table_mut)
        .expect("model provider was initialized as a table")
}

fn enable_codex_desktop_ultra(doc: &mut DocumentMut) {
    if doc.get("desktop").and_then(Item::as_table).is_none() {
        let inline_values = doc
            .get("desktop")
            .and_then(Item::as_inline_table)
            .map(|inline| {
                inline
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut desktop = Table::new();
        for (key, value) in inline_values {
            desktop.insert(&key, Item::Value(value));
        }
        doc["desktop"] = Item::Table(desktop);
    }

    let desktop = doc
        .get_mut("desktop")
        .and_then(Item::as_table_mut)
        .expect("desktop was initialized as a table");
    desktop["show-ultra-in-model-picker-slider"] = value(true);
    let Some(efforts) = desktop
        .get_mut("enabled-reasoning-efforts")
        .and_then(Item::as_array_mut)
    else {
        return;
    };
    if !efforts
        .iter()
        .any(|effort| effort.as_str() == Some("ultra"))
    {
        efforts.push("ultra");
    }
}

fn remove_previous_managed_provider_table(
    doc: &mut DocumentMut,
    managed_target_provider: Option<&str>,
    next_provider: &str,
) {
    let Some(previous_provider) = managed_target_provider else {
        return;
    };
    if previous_provider == next_provider || previous_provider == CODEX_OPENAI_PROVIDER_ID {
        return;
    }
    remove_model_provider_table(doc, previous_provider);
}

fn remove_model_provider_table(doc: &mut DocumentMut, provider_id: &str) {
    let Some(model_providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) else {
        return;
    };
    model_providers.remove(provider_id);
    if model_providers.is_empty() {
        doc["model_providers"] = Item::None;
    }
}

fn oauth_account_candidate(value: &Value) -> &Value {
    value
        .get("accounts")
        .and_then(Value::as_array)
        .and_then(|accounts| {
            accounts
                .iter()
                .find(|account| {
                    account
                        .get("platform")
                        .and_then(Value::as_str)
                        .is_none_or(|platform| platform.eq_ignore_ascii_case("openai"))
                        && account
                            .get("type")
                            .and_then(Value::as_str)
                            .is_none_or(|kind| kind.eq_ignore_ascii_case("oauth"))
                })
                .or_else(|| accounts.first())
        })
        .unwrap_or(value)
}

fn write_codex_auth_json(codex_dir: &Path, material: &Value) -> Result<()> {
    let auth_path = codex_dir.join("auth.json");
    let mut auth = if auth_path.exists() {
        let text = fs::read_to_string(&auth_path)
            .map_err(|source| CompanionError::io(&auth_path, source))?;
        let auth = serde_json::from_str::<Value>(&text).map_err(|source| {
            CompanionError::InvalidConfig(format!(
                "无法安全更新 Codex auth.json：现有文件不是有效 JSON: {source}"
            ))
        })?;
        if !auth.is_object() {
            return Err(CompanionError::InvalidConfig(
                "无法安全更新 Codex auth.json：现有文件不是 JSON object".to_string(),
            ));
        }
        auth
    } else {
        Value::Object(Default::default())
    };
    merge_codex_auth(&mut auth, material)?;
    if official_auth_mode_from_auth_json(material) == Some(OfficialAuthMode::Pat) {
        clear_stale_oauth_refresh_state(&mut auth);
    }
    let text = serde_json::to_string_pretty(&auth).map_err(|source| {
        CompanionError::InvalidConfig(format!("序列化 Codex auth.json 失败: {source}"))
    })?;
    atomic_write_private_file(&auth_path, format!("{text}\n").as_bytes())
}

fn clear_stale_oauth_refresh_state(auth: &mut Value) {
    const OAUTH_ROOT_FIELDS: &[&str] = &[
        "refresh_token",
        "refreshToken",
        "id_token",
        "idToken",
        "session_token",
        "sessionToken",
        "expires_at",
        "expiresAt",
        "expired",
        "last_refresh",
        "lastRefresh",
        "last_refresh_at",
        "lastRefreshAt",
        "refreshed_at",
        "refreshedAt",
    ];
    const OAUTH_TOKEN_FIELDS: &[&str] = &[
        "refresh_token",
        "refreshToken",
        "id_token",
        "idToken",
        "session_token",
        "sessionToken",
        "expires_at",
        "expiresAt",
        "expired",
        "last_refresh",
        "lastRefresh",
        "last_refresh_at",
        "lastRefreshAt",
        "refreshed_at",
        "refreshedAt",
    ];
    let Some(root) = auth.as_object_mut() else {
        return;
    };
    for field in OAUTH_ROOT_FIELDS {
        root.remove(*field);
    }
    let Some(tokens) = root.get_mut("tokens").and_then(Value::as_object_mut) else {
        return;
    };
    for field in OAUTH_TOKEN_FIELDS {
        tokens.remove(*field);
    }
}

fn merge_codex_auth(target: &mut Value, source: &Value) -> Result<()> {
    let Some(target_object) = target.as_object_mut() else {
        return Err(CompanionError::InvalidConfig(
            "Codex auth.json 不是 JSON object".to_string(),
        ));
    };
    let Some(source_object) = source.as_object() else {
        return Err(CompanionError::InvalidConfig(
            "provider auth 不是 JSON object".to_string(),
        ));
    };
    for (key, value) in source_object {
        if key == "tokens" && value.is_object() {
            let target_tokens = target_object
                .entry("tokens".to_string())
                .or_insert_with(|| Value::Object(Default::default()));
            if !target_tokens.is_object() {
                *target_tokens = Value::Object(Default::default());
            }
            if let (Some(target_tokens), Some(source_tokens)) =
                (target_tokens.as_object_mut(), value.as_object())
            {
                for (token_key, token_value) in source_tokens {
                    target_tokens.insert(token_key.clone(), token_value.clone());
                }
            }
        } else {
            target_object.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

fn write_codex_openai_api_key(codex_dir: &Path, api_key: &str) -> Result<()> {
    let mut auth = serde_json::Map::new();
    auth.insert(
        "auth_mode".to_string(),
        Value::String(CODEX_API_KEY_AUTH_MODE.to_string()),
    );
    auth.insert(
        "OPENAI_API_KEY".to_string(),
        Value::String(api_key.to_string()),
    );
    write_codex_auth_json(codex_dir, &Value::Object(auth))
}

#[cfg(all(target_os = "macos", not(test)))]
fn write_codex_keychain_to_dir(codex_dir: &Path, material: &Value) -> Result<()> {
    use sha2::{Digest, Sha256};

    let resolved_home = fs::canonicalize(codex_dir).unwrap_or_else(|_| codex_dir.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(resolved_home.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let digest_hex = format!("{digest:x}");
    let account = format!("cli|{}", &digest_hex[..16]);
    let secret = serde_json::to_string(material).map_err(|source| {
        CompanionError::InvalidConfig(format!("序列化 Codex Keychain 数据失败: {source}"))
    })?;
    let output = std::process::Command::new("security")
        .arg("add-generic-password")
        .arg("-U")
        .arg("-s")
        .arg(CODEX_KEYCHAIN_SERVICE)
        .arg("-a")
        .arg(account)
        .arg("-w")
        .arg(secret)
        .output()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("执行 security 写入 Keychain 失败: {source}"))
        })?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(CompanionError::InvalidConfig(format!(
        "写入 Codex Keychain 失败: {}",
        stderr.trim()
    )))
}

#[cfg(any(not(target_os = "macos"), test))]
fn write_codex_keychain_to_dir(_codex_dir: &Path, _material: &Value) -> Result<()> {
    Ok(())
}

fn pick_first_json_string(sources: &[&Value], paths: &[&[&str]]) -> Option<String> {
    sources
        .iter()
        .find_map(|source| pick_json_string(source, paths))
}

fn insert_optional_json_string(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<String>,
) {
    if let Some(value) = value {
        object.insert(key.to_string(), Value::String(value));
    }
}

fn insert_optional_json_value(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<Value>,
) {
    if let Some(value) = value {
        object.insert(key.to_string(), value);
    }
}

fn pick_first_json_value(sources: &[&Value], paths: &[&[&str]]) -> Option<Value> {
    sources.iter().find_map(|source| {
        paths.iter().find_map(|path| {
            let mut cursor = *source;
            for key in *path {
                cursor = cursor.get(*key)?;
            }
            (!cursor.is_null()).then(|| cursor.clone())
        })
    })
}

fn is_timestamp_value(value: &Value) -> bool {
    if value.as_i64().is_some() {
        return true;
    }
    let Some(text) = value.as_str().map(str::trim) else {
        return false;
    };
    text.parse::<i64>().is_ok() || chrono::DateTime::parse_from_rfc3339(text).is_ok()
}

fn pick_json_string(value: &Value, paths: &[&[&str]]) -> Option<String> {
    for path in paths {
        let mut cursor = value;
        let mut found = true;
        for key in *path {
            match cursor.get(*key) {
                Some(next) => cursor = next,
                None => {
                    found = false;
                    break;
                }
            }
        }
        if found {
            if let Some(text) = cursor
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                return Some(text.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompanionInstallKind {
    Relay,
    Direct,
}

impl CompanionInstallKind {
    fn as_str(self) -> &'static str {
        match self {
            CompanionInstallKind::Relay => "relay",
            CompanionInstallKind::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone)]
struct AuthRollback {
    bytes: Option<Vec<u8>>,
}

impl AuthRollback {
    fn capture(codex_dir: &Path) -> Result<Self> {
        let auth_path = codex_dir.join("auth.json");
        let bytes = if auth_path.exists() {
            Some(fs::read(&auth_path).map_err(|source| CompanionError::io(&auth_path, source))?)
        } else {
            None
        };
        Ok(Self { bytes })
    }

    fn restore(&self, codex_dir: &Path) -> Result<()> {
        let auth_path = codex_dir.join("auth.json");
        match self.bytes.as_deref() {
            Some(bytes) => atomic_write_private_file(&auth_path, bytes),
            None if auth_path.exists() => {
                fs::remove_file(&auth_path).map_err(|source| CompanionError::io(&auth_path, source))
            }
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone)]
struct ConfigRollback {
    bytes: Option<Vec<u8>>,
    permissions: Option<fs::Permissions>,
}

impl ConfigRollback {
    fn capture(config_path: &Path) -> Result<Self> {
        let (bytes, permissions) = if config_path.exists() {
            let metadata = fs::metadata(config_path)
                .map_err(|source| CompanionError::io(config_path, source))?;
            (
                Some(
                    fs::read(config_path)
                        .map_err(|source| CompanionError::io(config_path, source))?,
                ),
                Some(metadata.permissions()),
            )
        } else {
            (None, None)
        };
        Ok(Self { bytes, permissions })
    }

    fn restore(&self, config_path: &Path) -> Result<()> {
        match self.bytes.as_deref() {
            Some(bytes) => {
                fs::write(config_path, bytes)
                    .map_err(|source| CompanionError::io(config_path, source))?;
                if let Some(permissions) = self.permissions.clone() {
                    fs::set_permissions(config_path, permissions)
                        .map_err(|source| CompanionError::io(config_path, source))?;
                }
                Ok(())
            }
            None if config_path.exists() => fs::remove_file(config_path)
                .map_err(|source| CompanionError::io(config_path, source)),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CodexInstallSnapshot {
    model_preferences: codex_settings::PreferencesFilesRollback,
    config_path: PathBuf,
    auth_path: PathBuf,
    state_path: PathBuf,
    model_catalog_path: PathBuf,
    config: ConfigRollback,
    auth: ConfigRollback,
    state: ConfigRollback,
    model_catalog: ConfigRollback,
}

impl CodexInstallSnapshot {
    pub fn capture(codex_dir: &Path) -> Result<Self> {
        let config_path = codex_dir.join("config.toml");
        let auth_path = codex_dir.join("auth.json");
        let state_path = companion_state_path(codex_dir);
        let model_catalog_path = managed_model_catalog_path(codex_dir);
        Ok(Self {
            model_preferences: codex_settings::PreferencesFilesRollback::capture(codex_dir)?,
            config: ConfigRollback::capture(&config_path)?,
            auth: ConfigRollback::capture(&auth_path)?,
            state: ConfigRollback::capture(&state_path)?,
            model_catalog: ConfigRollback::capture(&model_catalog_path)?,
            config_path,
            auth_path,
            state_path,
            model_catalog_path,
        })
    }

    pub fn restore(self) -> Result<()> {
        let mut errors = Vec::new();
        if let Err(error) = self.model_preferences.restore() {
            errors.push(format!("model preferences: {error}"));
        }
        for (label, result) in [
            ("config.toml", self.config.restore(&self.config_path)),
            ("auth.json", self.auth.restore(&self.auth_path)),
            ("managed-state.json", self.state.restore(&self.state_path)),
            (
                MANAGED_MODEL_CATALOG_FILENAME,
                self.model_catalog.restore(&self.model_catalog_path),
            ),
        ] {
            if let Err(error) = result {
                errors.push(format!("{label}: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(CompanionError::InvalidConfig(format!(
                "恢复 Codex 安装前状态失败: {}",
                errors.join("；")
            )))
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ModelSettingsSnapshot {
    model_provider: Option<String>,
    model: Option<String>,
    model_catalog_json: Option<String>,
}

impl ModelSettingsSnapshot {
    fn capture(doc: &DocumentMut) -> Self {
        Self {
            model_provider: doc
                .get("model_provider")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            model: doc
                .get("model")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            model_catalog_json: doc
                .get("model_catalog_json")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ManagedConfigBackup {
    backup_root: String,
    config_backup: Option<String>,
    auth_backup: Option<String>,
    model_catalog_backup: Option<String>,
    previous_config_exists: bool,
    previous_auth_exists: bool,
    previous_model_catalog_exists: bool,
    previous_model_provider: Option<String>,
    auth_write_hash: Option<String>,
    auth_write_snapshot: Option<String>,
    official_auth_provider_id: Option<String>,
    model_catalog_write_hash: Option<String>,
    model_settings_before_reactivation: Option<ModelSettingsSnapshot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct CompanionConfigMarker {
    version: i64,
    written_at: Option<String>,
    backup_root: Option<String>,
    config_backup: Option<String>,
    auth_backup: Option<String>,
    model_catalog_backup: Option<String>,
    previous_config_exists: bool,
    previous_auth_exists: bool,
    previous_model_catalog_exists: bool,
    previous_model_provider: Option<String>,
    target_provider: Option<String>,
    install_kind: Option<String>,
    token_source: Option<String>,
    config_hash: Option<String>,
    auth_write_hash: Option<String>,
    auth_write_snapshot: Option<String>,
    official_auth_provider_id: Option<String>,
    model_catalog_write_hash: Option<String>,
    model_settings_before_reactivation: Option<ModelSettingsSnapshot>,
}

impl CompanionConfigMarker {
    fn from_legacy_doc(doc: &DocumentMut) -> Option<Self> {
        let marker = doc.get(COMPANION_MARKER_TABLE)?;
        if !marker
            .get("managed")
            .and_then(Item::as_bool)
            .unwrap_or(false)
        {
            return None;
        }
        Some(Self {
            version: marker
                .get("version")
                .and_then(Item::as_integer)
                .unwrap_or(1),
            written_at: marker
                .get("written_at")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            backup_root: marker
                .get("backup_root")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            config_backup: marker
                .get("config_backup")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            auth_backup: marker
                .get("auth_backup")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            model_catalog_backup: marker
                .get("model_catalog_backup")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            previous_config_exists: marker
                .get("previous_config_exists")
                .and_then(Item::as_bool)
                .unwrap_or(true),
            previous_auth_exists: marker
                .get("previous_auth_exists")
                .and_then(Item::as_bool)
                .unwrap_or(true),
            previous_model_catalog_exists: marker
                .get("previous_model_catalog_exists")
                .and_then(Item::as_bool)
                .unwrap_or(false),
            previous_model_provider: marker
                .get("previous_model_provider")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            target_provider: marker
                .get("target_provider")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            install_kind: marker
                .get("install_kind")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            token_source: marker
                .get("token_source")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            config_hash: marker
                .get("config_hash")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            auth_write_hash: marker
                .get("auth_write_hash")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            auth_write_snapshot: marker
                .get("auth_write_snapshot")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            official_auth_provider_id: marker
                .get("official_auth_provider_id")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            model_catalog_write_hash: marker
                .get("model_catalog_write_hash")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned),
            model_settings_before_reactivation: None,
        })
    }
}

fn companion_state_path(codex_dir: &Path) -> PathBuf {
    codex_dir.join(COMPANION_STATE_RELATIVE_PATH)
}

fn read_companion_state(codex_dir: &Path) -> Option<CompanionConfigMarker> {
    let path = companion_state_path(codex_dir);
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn load_companion_marker(codex_dir: &Path, doc: &DocumentMut) -> Option<CompanionConfigMarker> {
    read_companion_state(codex_dir).or_else(|| CompanionConfigMarker::from_legacy_doc(doc))
}

fn write_companion_state(codex_dir: &Path, marker: &CompanionConfigMarker) -> Result<()> {
    let path = companion_state_path(codex_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| CompanionError::io(parent, source))?;
    }
    let text = serde_json::to_string_pretty(marker).map_err(|source| {
        CompanionError::InvalidConfig(format!("序列化 Companion 管理状态失败: {source}"))
    })?;
    let temporary_path = path.with_extension("json.tmp");
    fs::write(&temporary_path, format!("{text}\n"))
        .map_err(|source| CompanionError::io(&temporary_path, source))?;
    fs::rename(&temporary_path, &path).map_err(|source| CompanionError::io(&path, source))
}

/// Mirrors a refreshed Companion OAuth file only for an older relay install
/// that explicitly owns the exact live auth file. Config-only takeover never
/// records this ownership, so preserved native logins cannot enter this path.
pub fn sync_managed_official_oauth_auth(
    codex_dir: Option<PathBuf>,
    provider: &ProviderConfig,
) -> Result<bool> {
    if provider.kind != ProviderKind::OfficialCodex {
        return Ok(false);
    }
    let Some(source_path) = provider_relay_auth_ref(provider)
        .and_then(|auth_ref| auth_ref.strip_prefix("file:"))
        .map(PathBuf::from)
    else {
        return Ok(false);
    };
    let source_auth = read_json_value(&source_path)?;
    if official_auth_mode_from_auth_json(&source_auth) != Some(OfficialAuthMode::OAuth) {
        return Ok(false);
    }
    let Some(material) = normalize_codex_oauth_auth(&source_auth) else {
        return Ok(false);
    };

    let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
    let config_path = codex_dir.join("config.toml");
    if !config_path.is_file() {
        return Ok(false);
    }
    let config = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?
        .parse::<DocumentMut>()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
    let Some(mut marker) = load_companion_marker(&codex_dir, &config) else {
        return Ok(false);
    };
    if marker.install_kind.as_deref() != Some(CompanionInstallKind::Relay.as_str())
        || marker.target_provider.as_deref() != Some(COMPANION_PROVIDER_ID)
        || marker.official_auth_provider_id.as_deref() != Some(provider.id.as_str())
    {
        return Ok(false);
    }
    let Some(expected_hash) = marker.auth_write_hash.as_deref() else {
        return Ok(false);
    };
    let Some(snapshot_path) = marker
        .auth_write_snapshot
        .as_deref()
        .map(|path| resolve_codex_relative(&codex_dir, path))
        .and_then(|path| canonical_existing_path_within_codex_dir(&codex_dir, &path))
    else {
        return Ok(false);
    };
    let auth_path = codex_dir.join("auth.json");
    let Some(auth_path) = canonical_existing_path_within_codex_dir(&codex_dir, &auth_path) else {
        return Ok(false);
    };
    if hash_file(&snapshot_path)? != expected_hash
        || !managed_auth_matches(
            &codex_dir,
            expected_hash,
            marker.auth_write_snapshot.as_deref(),
        )?
    {
        return Ok(false);
    }
    if read_json_value(&auth_path)? == material {
        return Ok(false);
    }

    let auth_rollback = AuthRollback::capture(&codex_dir)?;
    let snapshot_rollback = ConfigRollback::capture(&snapshot_path)?;
    let state_path = companion_state_path(&codex_dir);
    let state_rollback = ConfigRollback::capture(&state_path)?;

    write_optional_json(&auth_path, Some(&material))?;
    if let Err(error) = fs::copy(&auth_path, &snapshot_path)
        .map_err(|source| CompanionError::io(&snapshot_path, source))
    {
        let _ = auth_rollback.restore(&codex_dir);
        return Err(error);
    }
    marker.auth_write_hash = Some(hash_file(&auth_path)?);
    marker.written_at = Some(Local::now().to_rfc3339());
    if let Err(error) = write_companion_state(&codex_dir, &marker) {
        let auth_error = auth_rollback.restore(&codex_dir).err();
        let snapshot_error = snapshot_rollback.restore(&snapshot_path).err();
        let state_error = state_rollback.restore(&state_path).err();
        if let Some(rollback_error) = auth_error.or(snapshot_error).or(state_error) {
            return Err(CompanionError::InvalidConfig(format!(
                "同步 Codex OAuth 登录态失败: {error}；回滚镜像状态也失败: {rollback_error}"
            )));
        }
        return Err(error);
    }
    Ok(true)
}

fn remove_companion_state(codex_dir: &Path) -> Result<()> {
    let path = companion_state_path(codex_dir);
    if path.exists() {
        fs::remove_file(&path).map_err(|source| CompanionError::io(&path, source))?;
    }
    Ok(())
}

fn managed_provider_is_no_longer_active(codex_dir: &Path, doc: &DocumentMut) -> bool {
    let Some(managed_target) =
        load_companion_marker(codex_dir, doc).and_then(|marker| marker.target_provider)
    else {
        return false;
    };
    doc.get("model_provider").and_then(Item::as_str) != Some(managed_target.as_str())
}

fn prepare_config_write(
    codex_dir: &Path,
    config_path: &Path,
    doc: &mut DocumentMut,
) -> Result<ManagedConfigBackup> {
    let marker = load_companion_marker(codex_dir, doc);
    if let Some(marker) = marker {
        if !marker_hash_matches(doc, &marker) {
            snapshot_changed_config(codex_dir, config_path)?;
        }
        doc.as_table_mut().remove(COMPANION_MARKER_TABLE);
        if let Some(backup_root) = marker.backup_root {
            return Ok(ManagedConfigBackup {
                backup_root,
                config_backup: marker.config_backup,
                auth_backup: marker.auth_backup,
                model_catalog_backup: marker.model_catalog_backup,
                previous_config_exists: marker.previous_config_exists,
                previous_auth_exists: marker.previous_auth_exists,
                previous_model_catalog_exists: marker.previous_model_catalog_exists,
                previous_model_provider: marker.previous_model_provider,
                auth_write_hash: marker.auth_write_hash,
                auth_write_snapshot: marker.auth_write_snapshot,
                official_auth_provider_id: marker.official_auth_provider_id,
                model_catalog_write_hash: marker.model_catalog_write_hash,
                model_settings_before_reactivation: marker.model_settings_before_reactivation,
            });
        }
    }

    // `[codex_companion]` was used by older releases but is not part of Codex's
    // config schema. Always migrate it out before writing config.toml again.
    doc.as_table_mut().remove(COMPANION_MARKER_TABLE);

    let backup_root = create_backup_root(codex_dir)?;
    let config_backup = if config_path.exists() {
        backup_file_to_root(config_path, &backup_root, codex_dir)?
    } else {
        None
    };
    Ok(ManagedConfigBackup {
        backup_root: path_relative_to_codex_dir(&backup_root, codex_dir),
        config_backup,
        auth_backup: None,
        model_catalog_backup: None,
        previous_config_exists: config_path.exists(),
        previous_auth_exists: false,
        previous_model_catalog_exists: false,
        previous_model_provider: doc
            .get("model_provider")
            .and_then(Item::as_str)
            .map(ToOwned::to_owned),
        auth_write_hash: None,
        auth_write_snapshot: None,
        official_auth_provider_id: None,
        model_catalog_write_hash: None,
        model_settings_before_reactivation: None,
    })
}

fn ensure_auth_backup(backup: &mut ManagedConfigBackup, codex_dir: &Path) -> Result<()> {
    if backup.auth_backup.is_some() {
        return Ok(());
    }
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        backup.previous_auth_exists = false;
        return Ok(());
    }
    backup.previous_auth_exists = true;
    let backup_root = codex_dir.join(&backup.backup_root);
    backup.auth_backup = backup_file_to_root(&auth_path, &backup_root, codex_dir)?;
    Ok(())
}

fn record_auth_write(backup: &mut ManagedConfigBackup, codex_dir: &Path) -> Result<()> {
    let auth_path = codex_dir.join("auth.json");
    backup.auth_write_hash = Some(hash_file(&auth_path)?);
    let backup_root = codex_dir.join(&backup.backup_root);
    let snapshot_path = backup_root.join("managed-auth.json");
    fs::copy(&auth_path, &snapshot_path)
        .map_err(|source| CompanionError::io(&auth_path, source))?;
    backup.auth_write_snapshot = Some(path_relative_to_codex_dir(&snapshot_path, codex_dir));
    Ok(())
}

fn install_managed_model_catalog(
    codex_dir: &Path,
    doc: &mut DocumentMut,
    backup: &mut ManagedConfigBackup,
    requested_models: &[String],
    auth_rollback: &AuthRollback,
    model_settings_before_reactivation: Option<ModelSettingsSnapshot>,
) -> Result<ConfigRollback> {
    let catalog_path = managed_model_catalog_path(codex_dir);
    let catalog_rollback = match ConfigRollback::capture(&catalog_path) {
        Ok(rollback) => rollback,
        Err(error) => {
            return match auth_rollback.restore(codex_dir) {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(CompanionError::InvalidConfig(format!(
                    "准备 Codex 模型目录失败: {error}；恢复 auth.json 也失败: {rollback_error}"
                ))),
            };
        }
    };

    let reclaim_model_settings = if let Some(settings) = model_settings_before_reactivation {
        backup.model_settings_before_reactivation = Some(settings);
        true
    } else {
        false
    };
    let result = (|| -> Result<()> {
        let released_unmanaged_catalog = reclaim_model_settings_if_needed(
            codex_dir,
            doc,
            requested_models,
            reclaim_model_settings,
        );
        let has_explicit_models = requested_models.iter().any(|model| {
            let model = model.trim();
            !model.is_empty() && model != "default"
        });
        if !has_explicit_models {
            let managed_catalog_is_live = released_unmanaged_catalog
                || doc
                    .get("model_catalog_json")
                    .and_then(Item::as_str)
                    .is_some_and(|path| managed_model_catalog_pointer(codex_dir, path));
            if managed_catalog_is_live && backup.model_catalog_write_hash.is_some() {
                let restored = restore_model_catalog_contents(
                    codex_dir,
                    backup.previous_model_catalog_exists,
                    backup.model_catalog_backup.as_deref(),
                    backup.model_catalog_write_hash.as_deref(),
                )?;
                if restored {
                    let original_doc =
                        read_config_backup_doc(codex_dir, backup.config_backup.as_deref());
                    if let Some(original_catalog) = original_doc
                        .as_ref()
                        .and_then(|original| original.get("model_catalog_json"))
                    {
                        doc["model_catalog_json"] = original_catalog.clone();
                    } else {
                        doc.as_table_mut().remove("model_catalog_json");
                    }
                }
                backup.model_catalog_write_hash = None;
            }
            return Ok(());
        }

        let catalog_pointer_is_claimable = match doc.get("model_catalog_json") {
            None => true,
            Some(item) => item
                .as_str()
                .is_some_and(|path| managed_model_catalog_pointer(codex_dir, path)),
        };
        if !catalog_pointer_is_claimable {
            return Ok(());
        }

        if let Some(expected_hash) = backup.model_catalog_write_hash.as_deref() {
            if catalog_path.is_file() && hash_file(&catalog_path)? != expected_hash {
                let changed_backup_root = create_backup_root(codex_dir)?;
                backup_file(&catalog_path, &changed_backup_root, codex_dir)?;
            }
        } else {
            backup.previous_model_catalog_exists = catalog_path.is_file();
            if backup.previous_model_catalog_exists {
                let backup_root = codex_dir.join(&backup.backup_root);
                backup.model_catalog_backup =
                    backup_file_to_root(&catalog_path, &backup_root, codex_dir)?;
            }
        }

        let configured_model = doc.get("model").and_then(Item::as_str);
        let models = normalized_model_slugs(requested_models, configured_model);
        let catalog = build_model_catalog(codex_dir, &models)?;
        atomic_write_private_file(&catalog_path, &catalog)?;
        backup.model_catalog_write_hash = Some(hash_file(&catalog_path)?);
        doc["model_catalog_json"] = value(managed_catalog_config_pointer(
            codex_dir,
            doc,
            cfg!(windows),
        ));
        Ok(())
    })();

    if let Err(error) = result {
        let catalog_error = catalog_rollback.restore(&catalog_path).err();
        let auth_error = auth_rollback.restore(codex_dir).err();
        if let Some(rollback_error) = catalog_error.or(auth_error) {
            return Err(CompanionError::InvalidConfig(format!(
                "生成 Codex 模型目录失败: {error}；回滚安装状态也失败: {rollback_error}"
            )));
        }
        return Err(error);
    }

    Ok(catalog_rollback)
}

fn reclaim_model_settings_if_needed(
    codex_dir: &Path,
    doc: &mut DocumentMut,
    requested_models: &[String],
    reclaim: bool,
) -> bool {
    if !reclaim {
        return false;
    }
    let unmanaged_catalog_is_live = doc
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .is_some_and(|pointer| !managed_model_catalog_pointer(codex_dir, pointer));
    if unmanaged_catalog_is_live {
        // Reclaim only the config pointer. The referenced user file is preserved.
        doc.as_table_mut().remove("model_catalog_json");
    }
    let target_models = requested_models
        .iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty() && *model != "default")
        .map(str::to_string)
        .collect::<Vec<_>>();
    if target_models.is_empty() {
        // A native catalog is a partial, refreshable snapshot. Its absence of
        // a selected model is not evidence that the user's choice is invalid.
        return unmanaged_catalog_is_live;
    }
    let Some(default_model) = target_models.first() else {
        doc.as_table_mut().remove("model");
        return unmanaged_catalog_is_live;
    };
    let configured_model_is_valid = doc
        .get("model")
        .and_then(Item::as_str)
        .is_some_and(|model| target_models.iter().any(|candidate| candidate == model));
    if !configured_model_is_valid {
        doc["model"] = value(default_model);
    }
    unmanaged_catalog_is_live
}

fn restore_prior_auth_write_if_managed(
    backup: &mut ManagedConfigBackup,
    codex_dir: &Path,
) -> Result<bool> {
    let Some(expected_hash) = backup.auth_write_hash.as_deref() else {
        return Ok(false);
    };
    restore_managed_auth(
        codex_dir,
        backup.previous_auth_exists,
        backup.auth_backup.as_deref(),
        expected_hash,
        backup.auth_write_snapshot.as_deref(),
    )?;
    let auth_path = codex_dir.join("auth.json");
    backup.auth_backup = None;
    backup.previous_auth_exists = auth_path.exists();
    backup.auth_write_hash = None;
    backup.auth_write_snapshot = None;
    Ok(true)
}

fn finish_prior_auth_write_for_config_only(
    backup: &mut ManagedConfigBackup,
    codex_dir: &Path,
) -> Result<bool> {
    if backup.auth_write_hash.is_some()
        && codex_auth_has_official_credentials(codex_dir)?
        && !codex_auth_has_api_key(codex_dir)?
    {
        let auth_path = codex_dir.join("auth.json");
        backup.auth_backup = None;
        backup.previous_auth_exists = auth_path.exists();
        backup.auth_write_hash = None;
        backup.auth_write_snapshot = None;
        return Ok(false);
    }
    restore_prior_auth_write_if_managed(backup, codex_dir)
}

fn codex_auth_has_api_key(codex_dir: &Path) -> Result<bool> {
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        return Ok(false);
    }
    let auth = read_json_value(&auth_path)?;
    Ok(auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty()))
}

fn codex_auth_has_official_credentials(codex_dir: &Path) -> Result<bool> {
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        return Ok(false);
    }
    let auth = read_json_value(&auth_path)?;
    let null = Value::Null;
    let candidate = oauth_account_candidate(&auth);
    let tokens = candidate
        .get("tokens")
        .or_else(|| auth.get("tokens"))
        .unwrap_or(&null);
    let credentials = candidate
        .get("credentials")
        .or_else(|| auth.get("credentials"))
        .unwrap_or(&null);
    let auth_source = auth.get("auth").unwrap_or(&null);
    Ok(pick_first_json_string(
        &[tokens, credentials, auth_source, candidate, &auth],
        &[
            &["refresh_token"],
            &["refreshToken"],
            &["access_token"],
            &["accessToken"],
            &["id_token"],
            &["idToken"],
            &["session_token"],
            &["sessionToken"],
            &["credentials", "refresh_token"],
            &["credentials", "access_token"],
            &["tokens", "refresh_token"],
            &["tokens", "access_token"],
        ],
    )
    .is_some())
}

fn restore_managed_auth(
    codex_dir: &Path,
    previous_auth_exists: bool,
    auth_backup: Option<&str>,
    expected_hash: &str,
    auth_write_snapshot: Option<&str>,
) -> Result<()> {
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        return Ok(());
    }

    if managed_auth_matches(codex_dir, expected_hash, auth_write_snapshot)? {
        if previous_auth_exists {
            if let Some(backup_path) = auth_backup
                .map(|path| resolve_codex_relative(codex_dir, path))
                .filter(|path| path.is_file())
            {
                fs::copy(&backup_path, &auth_path)
                    .map_err(|source| CompanionError::io(&backup_path, source))?;
            }
        } else {
            fs::remove_file(&auth_path).map_err(|source| CompanionError::io(&auth_path, source))?;
        }
        return Ok(());
    }

    snapshot_changed_auth(codex_dir, &auth_path)?;
    let Some(managed_path) = auth_write_snapshot
        .map(|path| resolve_codex_relative(codex_dir, path))
        .filter(|path| path.is_file())
    else {
        // Markers created before managed auth snapshots cannot be merged safely.
        // The current user/Codex state wins and is left untouched.
        return Ok(());
    };
    let Ok(current) = read_json_value(&auth_path) else {
        return Ok(());
    };
    let Ok(managed) = read_json_value(&managed_path) else {
        return Ok(());
    };
    let original = auth_backup
        .map(|path| resolve_codex_relative(codex_dir, path))
        .filter(|path| path.is_file())
        .and_then(|path| read_json_value(&path).ok());
    let mut restored = reverse_managed_json(original.as_ref(), Some(&managed), Some(&current));
    preserve_user_auth_mode(&managed, &current, &mut restored);
    write_optional_json(&auth_path, restored.as_ref())
}

fn preserve_user_auth_mode(managed: &Value, current: &Value, restored: &mut Option<Value>) {
    let managed_key = managed.get("OPENAI_API_KEY");
    let current_key = current.get("OPENAI_API_KEY");
    let user_replaced_api_key = current_key != managed_key
        && current_key.is_some_and(|value| !value.is_null() && value.as_str().is_some());
    if !user_replaced_api_key {
        return;
    }
    let Some(auth_mode) = current.get("auth_mode").cloned() else {
        return;
    };
    if let Some(object) = restored.as_mut().and_then(Value::as_object_mut) {
        object.insert("auth_mode".to_string(), auth_mode);
    }
}

fn snapshot_changed_auth(codex_dir: &Path, auth_path: &Path) -> Result<()> {
    let backup_root = create_backup_root(codex_dir)?;
    backup_file(auth_path, &backup_root, codex_dir)
}

fn read_json_value(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).map_err(|source| CompanionError::io(path, source))?;
    serde_json::from_str(&text).map_err(|source| CompanionError::json(path, source))
}

fn write_optional_json(path: &Path, value: Option<&Value>) -> Result<()> {
    if let Some(value) = value {
        let text = serde_json::to_string_pretty(value).map_err(|source| {
            CompanionError::InvalidConfig(format!("序列化 Codex auth.json 失败: {source}"))
        })?;
        atomic_write_private_file(path, format!("{text}\n").as_bytes())
    } else if path.exists() {
        fs::remove_file(path).map_err(|source| CompanionError::io(path, source))
    } else {
        Ok(())
    }
}

fn reverse_managed_json(
    original: Option<&Value>,
    managed: Option<&Value>,
    current: Option<&Value>,
) -> Option<Value> {
    if current == managed {
        return original.cloned();
    }
    if original == managed {
        return current.cloned();
    }
    let (Some(managed_object), Some(current_object)) = (
        managed.and_then(Value::as_object),
        current.and_then(Value::as_object),
    ) else {
        return current.cloned();
    };
    let original_object = original.and_then(Value::as_object);
    let keys = original_object
        .into_iter()
        .flat_map(|object| object.keys())
        .chain(managed_object.keys())
        .chain(current_object.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut restored = serde_json::Map::new();
    for key in keys {
        if let Some(value) = reverse_managed_json(
            original_object.and_then(|object| object.get(&key)),
            managed_object.get(&key),
            current_object.get(&key),
        ) {
            restored.insert(key, value);
        }
    }
    Some(Value::Object(restored))
}

fn companion_marker(
    doc: &DocumentMut,
    backup: &ManagedConfigBackup,
    install_kind: CompanionInstallKind,
    target_provider: &str,
    token_source: &str,
) -> CompanionConfigMarker {
    CompanionConfigMarker {
        version: COMPANION_MARKER_VERSION,
        written_at: Some(Local::now().to_rfc3339()),
        backup_root: Some(backup.backup_root.clone()),
        config_backup: backup.config_backup.clone(),
        auth_backup: backup.auth_backup.clone(),
        model_catalog_backup: backup.model_catalog_backup.clone(),
        previous_config_exists: backup.previous_config_exists,
        previous_auth_exists: backup.previous_auth_exists,
        previous_model_catalog_exists: backup.previous_model_catalog_exists,
        previous_model_provider: backup.previous_model_provider.clone(),
        target_provider: Some(target_provider.to_string()),
        install_kind: Some(install_kind.as_str().to_string()),
        token_source: Some(token_source.to_string()),
        config_hash: Some(config_doc_hash(doc)),
        auth_write_hash: backup.auth_write_hash.clone(),
        auth_write_snapshot: backup.auth_write_snapshot.clone(),
        official_auth_provider_id: backup.official_auth_provider_id.clone(),
        model_catalog_write_hash: backup.model_catalog_write_hash.clone(),
        model_settings_before_reactivation: backup.model_settings_before_reactivation.clone(),
    }
}

fn marker_hash_matches(doc: &DocumentMut, marker: &CompanionConfigMarker) -> bool {
    let Some(expected) = marker
        .config_hash
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    config_doc_hash(doc) == expected
}

fn snapshot_changed_config(codex_dir: &Path, config_path: &Path) -> Result<()> {
    let backup_root = create_backup_root(codex_dir)?;
    backup_file(config_path, &backup_root, codex_dir)
}

fn config_doc_hash(doc: &DocumentMut) -> String {
    let mut clone = doc.clone();
    if clone.get(COMPANION_MARKER_TABLE).is_some() {
        clone[COMPANION_MARKER_TABLE]["config_hash"] = value("");
    }
    stable_hash_hex(&clone.to_string())
}

fn stable_hash_hex(text: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn hash_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|source| CompanionError::io(path, source))?;
    let mut hash = 0xcbf29ce484222325u64;
    for byte in &bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok(format!("{hash:016x}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexAuthShape {
    Missing,
    Empty,
    OfficialOAuth,
    ApiKey,
    ApiKeyAndOAuth,
}

impl CodexAuthShape {
    fn label(self) -> &'static str {
        match self {
            CodexAuthShape::Missing => "missing auth.json",
            CodexAuthShape::Empty => "empty auth.json",
            CodexAuthShape::OfficialOAuth => "official OAuth tokens",
            CodexAuthShape::ApiKey => "OPENAI_API_KEY",
            CodexAuthShape::ApiKeyAndOAuth => "OPENAI_API_KEY plus official OAuth tokens",
        }
    }

    fn relay_token_source(self) -> &'static str {
        match self {
            CodexAuthShape::OfficialOAuth | CodexAuthShape::ApiKeyAndOAuth => {
                "Companion relay injection from official OAuth/auth material"
            }
            CodexAuthShape::ApiKey => "Companion relay injection from API key auth material",
            CodexAuthShape::Missing | CodexAuthShape::Empty => {
                "Companion relay injection from selected provider"
            }
        }
    }

    fn has_official_oauth(self) -> bool {
        matches!(
            self,
            CodexAuthShape::OfficialOAuth | CodexAuthShape::ApiKeyAndOAuth
        )
    }
}

fn detect_codex_auth_shape(codex_dir: &Path) -> Result<CodexAuthShape> {
    let auth_path = codex_dir.join("auth.json");
    if !auth_path.exists() {
        return Ok(CodexAuthShape::Missing);
    }
    let text =
        fs::read_to_string(&auth_path).map_err(|source| CompanionError::io(&auth_path, source))?;
    let auth = serde_json::from_str::<Value>(&text).map_err(|source| {
        CompanionError::InvalidConfig(format!(
            "无法识别 Codex auth.json 风险：现有文件不是有效 JSON: {source}"
        ))
    })?;
    if !auth.is_object() {
        return Err(CompanionError::InvalidConfig(
            "无法识别 Codex auth.json 风险：现有文件不是 JSON object".to_string(),
        ));
    }
    Ok(classify_codex_auth_shape(&auth))
}

fn classify_codex_auth_shape(auth: &Value) -> CodexAuthShape {
    let has_api_key = auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    let null = Value::Null;
    let candidate = oauth_account_candidate(auth);
    let tokens = candidate
        .get("tokens")
        .or_else(|| auth.get("tokens"))
        .unwrap_or(&null);
    let credentials = candidate
        .get("credentials")
        .or_else(|| auth.get("credentials"))
        .unwrap_or(&null);
    let auth_source = auth.get("auth").unwrap_or(&null);
    let sources = [tokens, credentials, auth_source, candidate, auth];
    let has_oauth = pick_first_json_string(
        &sources,
        &[
            &["refresh_token"],
            &["refreshToken"],
            &["access_token"],
            &["accessToken"],
            &["id_token"],
            &["idToken"],
            &["session_token"],
            &["sessionToken"],
            &["chatgpt_account_id"],
            &["account_id"],
            &["accountId"],
            &["credentials", "refresh_token"],
            &["credentials", "access_token"],
            &["tokens", "refresh_token"],
            &["tokens", "access_token"],
        ],
    )
    .is_some();
    match (has_api_key, has_oauth) {
        (true, true) => CodexAuthShape::ApiKeyAndOAuth,
        (true, false) => CodexAuthShape::ApiKey,
        (false, true) => CodexAuthShape::OfficialOAuth,
        (false, false) => CodexAuthShape::Empty,
    }
}

fn direct_auth_warning(
    before: &CodexAuthShape,
    after: &CodexAuthShape,
    token_source: &str,
) -> String {
    let mut parts = vec![format!(
        "；auth.json: {} -> {}",
        before.label(),
        after.label()
    )];
    if before.has_official_oauth() && token_source.contains("API key") {
        parts.push(
            "；warning: direct API key mode updates OPENAI_API_KEY while preserving existing OAuth refresh data"
                .to_string(),
        );
    }
    parts.concat()
}

pub fn uninstall_companion_provider(codex_dir: Option<PathBuf>) -> Result<CodexInstallStatus> {
    let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
    let config_path = codex_dir.join("config.toml");
    if !config_path.exists() {
        if let Some(marker) = read_companion_state(&codex_dir) {
            let auth_rollback = AuthRollback::capture(&codex_dir)?;
            let catalog_path = managed_model_catalog_path(&codex_dir);
            let catalog_rollback = ConfigRollback::capture(&catalog_path)?;
            if let Err(error) = restore_auth_from_marker(&codex_dir, &marker)
                .and_then(|_| restore_model_catalog_from_marker(&codex_dir, &marker))
            {
                let auth_error = auth_rollback.restore(&codex_dir).err();
                let catalog_error = catalog_rollback.restore(&catalog_path).err();
                if let Some(rollback_error) = auth_error.or(catalog_error) {
                    return Err(CompanionError::InvalidConfig(format!(
                        "卸载恢复失败: {error}；回滚卸载状态也失败: {rollback_error}"
                    )));
                }
                return Err(error);
            }
            remove_companion_state(&codex_dir)?;
        }
        return doctor(codex_dir, &RelayConfig::default());
    }
    let current = fs::read_to_string(&config_path)
        .map_err(|source| CompanionError::io(&config_path, source))?;
    let doc = current.parse::<DocumentMut>().map_err(|source| {
        CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
    })?;
    let marker = match load_companion_marker(&codex_dir, &doc) {
        Some(marker) => marker,
        None => {
            return uninstall_legacy_companion_provider(codex_dir, config_path, doc);
        }
    };
    let live_provider = doc.get("model_provider").and_then(Item::as_str);
    let marker_metadata_matches =
        matches!(marker.install_kind.as_deref(), Some("relay" | "direct"))
            && marker.target_provider.as_deref() == live_provider;
    let config_backup_available =
        !marker.previous_config_exists || read_original_config_doc(&codex_dir, &marker).is_some();
    let config_changed =
        !marker_hash_matches(&doc, &marker) || !marker_metadata_matches || !config_backup_available;
    if config_changed {
        snapshot_changed_config(&codex_dir, &config_path)?;
    }
    restore_managed_install(&codex_dir, &config_path, &marker, doc)?;
    remove_companion_state(&codex_dir)?;
    doctor(codex_dir, &RelayConfig::default())
}

fn uninstall_legacy_companion_provider(
    codex_dir: PathBuf,
    config_path: PathBuf,
    mut doc: DocumentMut,
) -> Result<CodexInstallStatus> {
    let live_provider = doc.get("model_provider").and_then(Item::as_str);
    if live_provider == Some(COMPANION_PROVIDER_ID) {
        doc["model_provider"] = value("openai");
    }
    restore_model_provider_entry(&mut doc, None, COMPANION_PROVIDER_ID);
    doc.as_table_mut().remove(COMPANION_MARKER_TABLE);
    fs::write(&config_path, doc.to_string())
        .map_err(|source| CompanionError::io(&config_path, source))?;
    remove_companion_state(&codex_dir)?;
    doctor(codex_dir, &RelayConfig::default())
}

fn restore_managed_install(
    codex_dir: &Path,
    config_path: &Path,
    marker: &CompanionConfigMarker,
    current_doc: DocumentMut,
) -> Result<()> {
    let config_rollback = ConfigRollback::capture(config_path)?;
    let auth_rollback = AuthRollback::capture(codex_dir)?;
    let catalog_path = managed_model_catalog_path(codex_dir);
    let catalog_rollback = ConfigRollback::capture(&catalog_path)?;
    let restore_result =
        restore_changed_config_from_marker(codex_dir, config_path, marker, current_doc)
            .and_then(|_| restore_auth_from_marker(codex_dir, marker))
            .and_then(|_| restore_model_catalog_from_marker(codex_dir, marker));
    if let Err(error) = restore_result {
        let config_error = config_rollback.restore(config_path).err();
        let auth_error = auth_rollback.restore(codex_dir).err();
        let catalog_error = catalog_rollback.restore(&catalog_path).err();
        if let Some(rollback_error) = config_error.or(auth_error).or(catalog_error) {
            return Err(CompanionError::InvalidConfig(format!(
                "卸载恢复失败: {error}；尝试回滚卸载状态也失败: {rollback_error}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn restore_changed_config_from_marker(
    codex_dir: &Path,
    config_path: &Path,
    marker: &CompanionConfigMarker,
    mut current_doc: DocumentMut,
) -> Result<()> {
    let original_doc = read_original_config_doc(codex_dir, marker);

    let live_provider = current_doc
        .get("model_provider")
        .and_then(Item::as_str)
        .map(ToOwned::to_owned);
    let model_settings_before_reactivation = (live_provider.as_deref()
        == marker.target_provider.as_deref())
    .then_some(marker.model_settings_before_reactivation.as_ref())
    .flatten();
    if live_provider.as_deref() == marker.target_provider.as_deref() {
        if let Some(settings) = model_settings_before_reactivation {
            restore_optional_config_string(
                &mut current_doc,
                "model_provider",
                settings.model_provider.as_deref(),
            );
        } else if let Some(original_provider) = original_doc
            .as_ref()
            .and_then(|doc| doc.get("model_provider"))
        {
            current_doc["model_provider"] = original_provider.clone();
        } else if let Some(previous_provider) = marker.previous_model_provider.as_deref() {
            current_doc["model_provider"] = value(previous_provider);
        } else {
            current_doc["model_provider"] = Item::None;
        }
    }

    if let Some(target_provider) = marker.target_provider.as_deref() {
        restore_model_provider_entry(&mut current_doc, original_doc.as_ref(), target_provider);
    }
    if let Some(previous_provider) = marker.previous_model_provider.as_deref() {
        restore_missing_model_provider_entry(
            &mut current_doc,
            original_doc.as_ref(),
            previous_provider,
        );
    }
    if current_doc.get("openai_base_url").is_none() {
        if let Some(original_base_url) = original_doc
            .as_ref()
            .and_then(|doc| doc.get("openai_base_url"))
        {
            current_doc["openai_base_url"] = original_base_url.clone();
        }
    }
    if let Some(settings) = model_settings_before_reactivation {
        restore_optional_config_string(&mut current_doc, "model", settings.model.as_deref());
        restore_optional_config_string(
            &mut current_doc,
            "model_catalog_json",
            settings.model_catalog_json.as_deref(),
        );
    } else {
        let managed_catalog_is_live = current_doc
            .get("model_catalog_json")
            .and_then(Item::as_str)
            .is_some_and(|path| managed_model_catalog_pointer(codex_dir, path));
        if managed_catalog_is_live {
            if let Some(original_catalog) = original_doc
                .as_ref()
                .and_then(|doc| doc.get("model_catalog_json"))
            {
                current_doc["model_catalog_json"] = original_catalog.clone();
            } else {
                current_doc.as_table_mut().remove("model_catalog_json");
            }
        }
    }
    let managed_file_auth_store = current_doc
        .get("cli_auth_credentials_store")
        .and_then(Item::as_str)
        == Some("file");
    if managed_file_auth_store {
        if let Some(original_auth_store) = original_doc
            .as_ref()
            .and_then(|doc| doc.get("cli_auth_credentials_store"))
        {
            current_doc["cli_auth_credentials_store"] = original_auth_store.clone();
        } else {
            current_doc
                .as_table_mut()
                .remove("cli_auth_credentials_store");
        }
    }
    current_doc.as_table_mut().remove(COMPANION_MARKER_TABLE);
    if !marker.previous_config_exists && current_doc.as_table().is_empty() {
        if config_path.exists() {
            fs::remove_file(config_path)
                .map_err(|source| CompanionError::io(config_path, source))?;
        }
        return Ok(());
    }
    fs::write(config_path, current_doc.to_string())
        .map_err(|source| CompanionError::io(config_path, source))
}

fn restore_optional_config_string(doc: &mut DocumentMut, key: &str, previous: Option<&str>) {
    if let Some(previous) = previous {
        doc[key] = value(previous);
    } else {
        doc.as_table_mut().remove(key);
    }
}

fn read_original_config_doc(
    codex_dir: &Path,
    marker: &CompanionConfigMarker,
) -> Option<DocumentMut> {
    read_config_backup_doc(codex_dir, marker.config_backup.as_deref())
}

fn read_config_backup_doc(codex_dir: &Path, backup: Option<&str>) -> Option<DocumentMut> {
    let backup_path = backup.map(|backup| resolve_codex_relative(codex_dir, backup))?;
    let text = fs::read_to_string(backup_path).ok()?;
    text.parse::<DocumentMut>().ok()
}

fn restore_model_provider_entry(
    current_doc: &mut DocumentMut,
    original_doc: Option<&DocumentMut>,
    provider_id: &str,
) {
    let original = original_doc
        .and_then(|doc| doc.get("model_providers"))
        .and_then(|providers| providers.get(provider_id))
        .cloned();
    if let Some(original) = original {
        current_doc["model_providers"][provider_id] = original;
        return;
    }
    if let Some(providers) = current_doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        providers.remove(provider_id);
        if providers.is_empty() {
            current_doc["model_providers"] = Item::None;
        }
    }
}

fn restore_missing_model_provider_entry(
    current_doc: &mut DocumentMut,
    original_doc: Option<&DocumentMut>,
    provider_id: &str,
) {
    let already_present = current_doc
        .get("model_providers")
        .and_then(|providers| providers.get(provider_id))
        .is_some();
    if already_present {
        return;
    }
    if let Some(original) = original_doc
        .and_then(|doc| doc.get("model_providers"))
        .and_then(|providers| providers.get(provider_id))
        .cloned()
    {
        current_doc["model_providers"][provider_id] = original;
    }
}

fn restore_auth_from_marker(codex_dir: &Path, marker: &CompanionConfigMarker) -> Result<()> {
    let Some(expected_hash) = marker.auth_write_hash.as_deref() else {
        return Ok(());
    };
    restore_managed_auth(
        codex_dir,
        marker.previous_auth_exists,
        marker.auth_backup.as_deref(),
        expected_hash,
        marker.auth_write_snapshot.as_deref(),
    )
}

fn restore_model_catalog_from_marker(
    codex_dir: &Path,
    marker: &CompanionConfigMarker,
) -> Result<()> {
    restore_model_catalog_contents(
        codex_dir,
        marker.previous_model_catalog_exists,
        marker.model_catalog_backup.as_deref(),
        marker.model_catalog_write_hash.as_deref(),
    )?;
    Ok(())
}

fn restore_model_catalog_contents(
    codex_dir: &Path,
    previous_catalog_exists: bool,
    catalog_backup: Option<&str>,
    expected_hash: Option<&str>,
) -> Result<bool> {
    let Some(expected_hash) = expected_hash else {
        return Ok(false);
    };
    let catalog_path = managed_model_catalog_path(codex_dir);
    if catalog_path.exists() && !catalog_path.is_file() {
        return Ok(false);
    }
    if catalog_path.is_file() && hash_file(&catalog_path)? != expected_hash {
        let changed_backup_root = create_backup_root(codex_dir)?;
        backup_file(&catalog_path, &changed_backup_root, codex_dir)?;
        return Ok(false);
    }
    if previous_catalog_exists {
        if let Some(backup_path) = catalog_backup
            .map(|path| resolve_codex_relative(codex_dir, path))
            .filter(|path| path.is_file())
        {
            fs::copy(&backup_path, &catalog_path)
                .map_err(|source| CompanionError::io(&backup_path, source))?;
        } else {
            return Ok(false);
        }
    } else if catalog_path.exists() {
        fs::remove_file(&catalog_path)
            .map_err(|source| CompanionError::io(&catalog_path, source))?;
    }
    Ok(true)
}

/// Only the active Companion endpoint is eligible for transport migration.
/// Direct providers and inactive Companion tables belong to other launches.
pub fn relay_transport_needs_migration(codex_dir: &Path, relay: &RelayConfig) -> Result<bool> {
    if !doctor(codex_dir.to_path_buf(), relay)?.installed {
        return Ok(false);
    }
    let path = codex_dir.join("config.toml");
    let current = fs::read_to_string(&path).map_err(|source| CompanionError::io(&path, source))?;
    let doc = current.parse::<DocumentMut>().map_err(|source| {
        CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
    })?;
    Ok(doc["model_providers"][COMPANION_PROVIDER_ID]
        .get("supports_websockets")
        .and_then(Item::as_bool)
        != Some(false))
}

pub fn doctor(codex_dir: PathBuf, relay: &RelayConfig) -> Result<CodexInstallStatus> {
    let config_path = codex_dir.join("config.toml");
    let mut model_provider = None;
    let mut installed = false;
    let mut token_source = None;
    if config_path.exists() {
        let current = fs::read_to_string(&config_path)
            .map_err(|source| CompanionError::io(&config_path, source))?;
        if let Ok(doc) = current.parse::<DocumentMut>() {
            token_source = load_companion_marker(&codex_dir, &doc).and_then(|marker| {
                let live_provider = doc.get("model_provider").and_then(Item::as_str);
                if marker.target_provider.as_deref() == live_provider {
                    marker.token_source
                } else {
                    None
                }
            });
            model_provider = doc
                .get("model_provider")
                .and_then(Item::as_str)
                .map(ToOwned::to_owned);
            installed = model_provider.as_deref() == Some(COMPANION_PROVIDER_ID)
                && doc
                    .get("model_providers")
                    .and_then(|item| item.get(COMPANION_PROVIDER_ID))
                    .and_then(|item| item.get("base_url"))
                    .and_then(Item::as_str)
                    .is_some_and(|value| value == relay.base_url());
        }
    }
    let message = if installed {
        "Codex 已配置为使用本地代理".to_string()
    } else if let Some(provider) = model_provider.as_deref() {
        format!("Codex 当前配置 provider: {provider}")
    } else if config_path.exists() {
        "Codex 配置存在，但尚未设置 model_provider".to_string()
    } else {
        "Codex 配置尚未创建，可在设置里写入本地代理配置".to_string()
    };
    let message = if let Some(token_source) = token_source.as_deref() {
        format!("{message}；Token source: {token_source}")
    } else {
        message
    };
    Ok(CodexInstallStatus {
        codex_dir,
        config_path,
        installed,
        model_provider,
        companion_base_url: relay.base_url(),
        message,
    })
}

pub fn repair_state(options: RepairOptions) -> Result<RepairOutcome> {
    repair_state_inner(options, true)
}

/// Automatic startup repairs use the authoritative SQLite index, never scan
/// or rewrite archived JSONL. Explicit repair_state retains the full repair.
pub fn repair_state_for_launch(options: RepairOptions) -> Result<RepairOutcome> {
    let outcome = repair_state_inner(options, false)?;
    if !outcome.plan.dry_run {
        launch_repair::record_progress(&outcome)?;
    }
    Ok(outcome)
}

pub fn launch_repair_progress(codex_dir: &Path) -> Result<Option<LaunchRepairProgress>> {
    launch_repair::read_progress(codex_dir)
}

fn repair_state_inner(options: RepairOptions, scan_history: bool) -> Result<RepairOutcome> {
    if !options.history && !options.plugins {
        return Err(CompanionError::InvalidConfig(
            "修复需要指定 --history、--plugins 或同时指定两者".to_string(),
        ));
    }
    if !options.codex_dir.exists() {
        return Err(CompanionError::InvalidConfig(format!(
            "Codex 目录不存在: {}",
            options.codex_dir.display()
        )));
    }
    let target_provider_id = resolve_repair_target_provider_id(
        &options.codex_dir,
        options.target_provider_id.as_deref(),
    )?;

    let jsonl_files = if options.history && scan_history {
        collect_history_jsonl_files(&options.codex_dir)
    } else {
        Vec::new()
    };
    let plugin_files = if options.plugins {
        collect_plugin_json_files(&options.codex_dir)
    } else {
        Vec::new()
    };
    let db_path = if options.history {
        sqlite_repair::database_path(&options.codex_dir)?
    } else {
        options.codex_dir.join(CODEX_STATE_DB_FILENAME)
    };

    let mut source_provider_ids = collect_jsonl_provider_ids(&jsonl_files)?;
    if options.history && db_path.exists() {
        source_provider_ids.extend(collect_sqlite_provider_ids(&db_path)?);
    }
    if options.plugins {
        source_provider_ids.extend(collect_plugin_provider_ids(&plugin_files)?);
    }
    source_provider_ids.remove(target_provider_id.as_str());

    let session_metadata = if options.history {
        collect_session_metadata(&jsonl_files)?
    } else {
        Default::default()
    };
    let state_rows = if options.history && db_path.exists() {
        if scan_history {
            count_sqlite_rows_to_repair(
                &db_path,
                &source_provider_ids,
                &target_provider_id,
                &session_metadata,
            )?
        } else {
            launch_repair::pending_rows(&db_path, &target_provider_id)?
        }
    } else {
        0
    };
    let history_lines = if options.history {
        count_jsonl_lines_to_migrate(&jsonl_files, &source_provider_ids)?
    } else {
        0
    };

    let plan = RepairPlan {
        codex_dir: options.codex_dir.clone(),
        target_provider_id: target_provider_id.clone(),
        history_files: jsonl_files.len(),
        history_lines,
        plugin_files: plugin_files.len(),
        state_rows,
        source_provider_ids: source_provider_ids.iter().cloned().collect(),
        dry_run: options.dry_run,
    };

    if source_provider_ids.is_empty() && state_rows == 0 {
        return Ok(RepairOutcome {
            plan,
            backup_root: None,
            migrated_history_files: 0,
            migrated_history_lines: 0,
            migrated_plugin_files: 0,
            migrated_state_rows: 0,
            skipped_reason: Some(format!(
                "未发现需要迁移到 {target_provider_id} 的 provider namespace"
            )),
        });
    }

    if options.dry_run {
        return Ok(RepairOutcome {
            plan,
            backup_root: None,
            migrated_history_files: 0,
            migrated_history_lines: 0,
            migrated_plugin_files: 0,
            migrated_state_rows: 0,
            skipped_reason: None,
        });
    }

    let (
        backup_root,
        (
            migrated_history_files,
            migrated_history_lines,
            migrated_plugin_files,
            migrated_state_rows,
        ),
    ) = run_repair_transaction(&options.codex_dir, |backup_root| {
        let mut migrated_history_files = 0;
        let mut migrated_history_lines = 0;
        let mut migrated_plugin_files = 0;
        let mut migrated_state_rows = 0;
        let sqlite_transaction = if options.history && db_path.exists() && state_rows > 0 {
            let root = ensure_repair_backup_root(backup_root, &options.codex_dir)?;
            Some(sqlite_repair::begin(&db_path, root)?)
        } else {
            None
        };

        if options.history && history_lines > 0 {
            let backup_root = ensure_repair_backup_root(backup_root, &options.codex_dir)?;
            let history_migration = rewrite_history_files(
                &jsonl_files,
                &source_provider_ids,
                &target_provider_id,
                backup_root,
                &options.codex_dir,
            )?;
            migrated_history_files = history_migration.files;
            migrated_history_lines = history_migration.lines;
        }

        if let Some(connection) = sqlite_transaction.as_ref() {
            migrated_state_rows = if scan_history {
                repair_sqlite_threads(
                    connection,
                    &source_provider_ids,
                    &target_provider_id,
                    &session_metadata,
                )?
            } else {
                launch_repair::migrate_pending(connection, &target_provider_id)?
            };
        }

        for path in &plugin_files {
            if rewrite_plugin_file(
                path,
                &source_provider_ids,
                &target_provider_id,
                backup_root,
                &options.codex_dir,
            )? {
                migrated_plugin_files += 1;
            }
        }

        if let Some(connection) = sqlite_transaction {
            sqlite_repair::commit(connection)?;
        }
        Ok((
            migrated_history_files,
            migrated_history_lines,
            migrated_plugin_files,
            migrated_state_rows,
        ))
    })?;

    let skipped_reason =
        if migrated_history_files == 0 && migrated_plugin_files == 0 && migrated_state_rows == 0 {
            Some(format!(
                "未发现需要迁移到 {target_provider_id} 的可合并状态"
            ))
        } else {
            None
        };

    Ok(RepairOutcome {
        plan,
        backup_root,
        migrated_history_files,
        migrated_history_lines,
        migrated_plugin_files,
        migrated_state_rows,
        skipped_reason,
    })
}

fn resolve_repair_target_provider_id(codex_dir: &Path, requested: Option<&str>) -> Result<String> {
    if let Some(provider_id) = requested.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(provider_id.to_string());
    }

    let config_path = codex_dir.join("config.toml");
    if config_path.exists() {
        let current = fs::read_to_string(&config_path)
            .map_err(|source| CompanionError::io(&config_path, source))?;
        let doc = current.parse::<DocumentMut>().map_err(|source| {
            CompanionError::InvalidConfig(format!("invalid Codex config TOML: {source}"))
        })?;
        if let Some(provider_id) = doc
            .get("model_provider")
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(provider_id.to_string());
        }
    }

    if codex_auth_json_looks_like_official_account(codex_dir) {
        return Ok(CODEX_OPENAI_PROVIDER_ID.to_string());
    }

    Ok(COMPANION_PROVIDER_ID.to_string())
}

fn collect_history_jsonl_files(root: &Path) -> Vec<PathBuf> {
    ["sessions", "archived_sessions"]
        .iter()
        .map(|dir| root.join(dir))
        .filter(|dir| dir.exists())
        .flat_map(|dir| collect_files(&dir, "jsonl"))
        .collect()
}

fn collect_files(root: &Path, extension: &str) -> Vec<PathBuf> {
    WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| !is_repair_backup_path(entry.path()))
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| path.extension().is_some_and(|value| value == extension))
        .collect()
}

fn codex_auth_json_looks_like_official_account(codex_dir: &Path) -> bool {
    let auth_path = codex_dir.join("auth.json");
    let Ok(text) = fs::read_to_string(&auth_path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let auth_mode = pick_json_string(&value, &[&["auth_mode"], &["authMode"]]);
    if auth_mode
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case(CODEX_API_KEY_AUTH_MODE))
    {
        return false;
    }
    pick_json_string(
        &value,
        &[
            &["tokens", "access_token"],
            &["credentials", "access_token"],
            &["access_token"],
            &["token"],
        ],
    )
    .is_some()
}

fn is_repair_backup_path(path: &Path) -> bool {
    let parts = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    parts
        .windows(2)
        .any(|window| window[0] == "backups" && window[1] == "codex-companion")
}

fn collect_plugin_json_files(root: &Path) -> Vec<PathBuf> {
    let known_dirs = [
        "plugins",
        "plugin-state",
        "plugin_state",
        "mcp",
        "mcp_state",
    ];
    known_dirs
        .iter()
        .map(|dir| root.join(dir))
        .filter(|dir| dir.exists())
        .flat_map(|dir| collect_files(&dir, "json"))
        .collect()
}

fn collect_plugin_provider_ids(files: &[PathBuf]) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for path in files {
        let text = fs::read_to_string(path).map_err(|source| CompanionError::io(path, source))?;
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            collect_provider_fields(&value, &mut ids);
        }
    }
    Ok(ids)
}

fn collect_provider_fields(value: &Value, ids: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if is_provider_field_key(key) {
                    if let Some(current) = child.as_str().filter(|value| !value.is_empty()) {
                        ids.insert(current.to_string());
                        continue;
                    }
                }
                collect_provider_fields(child, ids);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_provider_fields(item, ids);
            }
        }
        _ => {}
    }
}

fn collect_jsonl_provider_ids(files: &[PathBuf]) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for path in files {
        let file = fs::File::open(path).map_err(|source| CompanionError::io(path, source))?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|source| CompanionError::io(path, source))?;
            if let Some(provider) = session_meta_provider(&line) {
                ids.insert(provider);
            }
        }
    }
    Ok(ids)
}

fn collect_session_metadata(files: &[PathBuf]) -> Result<BTreeMap<String, SessionMetadata>> {
    let mut metadata = BTreeMap::new();
    for path in files {
        let file = fs::File::open(path).map_err(|source| CompanionError::io(path, source))?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|source| CompanionError::io(path, source))?;
            let Some((id, mut entry)) = session_meta_metadata(&line) else {
                continue;
            };
            entry
                .rollout_path
                .get_or_insert_with(|| path.display().to_string());
            metadata
                .entry(id)
                .and_modify(|current: &mut SessionMetadata| current.merge_missing(&entry))
                .or_insert(entry);
        }
    }
    Ok(metadata)
}

impl SessionMetadata {
    fn merge_missing(&mut self, other: &SessionMetadata) {
        if self.cwd.as_deref().is_none_or(str::is_empty) {
            self.cwd = other.cwd.clone();
        }
        if self.rollout_path.as_deref().is_none_or(str::is_empty) {
            self.rollout_path = other.rollout_path.clone();
        }
    }
}

fn session_meta_provider(line: &str) -> Option<String> {
    if !line.contains("session_meta") || !line.contains("model_provider") {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    value
        .get("payload")?
        .get("model_provider")?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn session_meta_metadata(line: &str) -> Option<(String, SessionMetadata)> {
    if !line.contains("session_meta") {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let payload = value.get("payload")?;
    let id = payload
        .get("id")?
        .as_str()
        .filter(|value| !value.is_empty())?
        .to_string();
    Some((
        id,
        SessionMetadata {
            cwd: payload
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            rollout_path: payload
                .get("rollout_path")
                .or_else(|| payload.get("rolloutPath"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
        },
    ))
}

fn count_jsonl_lines_to_migrate(files: &[PathBuf], source_ids: &BTreeSet<String>) -> Result<usize> {
    if source_ids.is_empty() {
        return Ok(0);
    }
    let mut count = 0;
    for path in files {
        let file = fs::File::open(path).map_err(|source| CompanionError::io(path, source))?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|source| CompanionError::io(path, source))?;
            if session_meta_provider(&line).is_some_and(|provider| source_ids.contains(&provider)) {
                count += 1;
            }
        }
    }
    Ok(count)
}

#[derive(Debug, Default)]
struct HistoryMigration {
    files: usize,
    lines: usize,
}

fn rewrite_history_files(
    files: &[PathBuf],
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
    backup_root: &Path,
    codex_dir: &Path,
) -> Result<HistoryMigration> {
    let mut total = HistoryMigration::default();
    if source_ids.is_empty() {
        return Ok(total);
    }
    for path in files {
        let changed =
            repair_history::rewrite(path, source_ids, target_provider_id, backup_root, codex_dir)?;
        total.files += usize::from(changed > 0);
        total.lines += changed;
    }
    Ok(total)
}

fn rewrite_session_meta_provider_line(
    line: &str,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
) -> Result<Option<String>> {
    if !line.contains("session_meta") || !line.contains("model_provider") {
        return Ok(None);
    }
    let mut value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    if value.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Ok(None);
    }
    let Some(provider) = value
        .get("payload")
        .and_then(|payload| payload.get("model_provider"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    if !source_ids.contains(provider) {
        return Ok(None);
    }
    let usage_provider = provider.to_string();
    if let Some(payload) = value.get_mut("payload").and_then(Value::as_object_mut) {
        // Resumability uses the active namespace; historical usage must retain its source.
        payload
            .entry("companion_usage_provider")
            .or_insert(Value::String(usage_provider));
        payload.insert(
            "model_provider".to_string(),
            Value::String(target_provider_id.to_string()),
        );
    }
    let next = serde_json::to_string(&value).map_err(|source| {
        CompanionError::InvalidConfig(format!("JSONL rewrite failed: {source}"))
    })?;
    Ok(Some(next))
}

fn collect_sqlite_provider_ids(path: &Path) -> Result<BTreeSet<String>> {
    let conn = open_sqlite(path)?;
    let mut stmt = conn
        .prepare("SELECT DISTINCT model_provider FROM threads WHERE model_provider IS NOT NULL")
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite query failed: {source}"))
        })?;
    let values = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite query failed: {source}"))
        })?;
    let mut ids = BTreeSet::new();
    for value in values {
        let value = value.map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite row failed: {source}"))
        })?;
        if !value.is_empty() {
            ids.insert(value);
        }
    }
    Ok(ids)
}

fn count_sqlite_rows_to_repair(
    path: &Path,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
    metadata: &BTreeMap<String, SessionMetadata>,
) -> Result<usize> {
    let conn = open_sqlite(path)?;
    if !sqlite_threads_have_repair_columns(&conn)? {
        return Ok(0);
    }
    let mut stmt = conn
        .prepare("SELECT id, model_provider, cwd, rollout_path FROM threads")
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite query failed: {source}"))
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok(SqliteThreadRow {
                id: row.get(0)?,
                model_provider: row.get(1)?,
                cwd: row.get(2)?,
                rollout_path: row.get(3)?,
            })
        })
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite query failed: {source}"))
        })?;
    let mut total = 0;
    for row in rows {
        let row = row.map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite row failed: {source}"))
        })?;
        if sqlite_thread_needs_repair(&row, source_ids, target_provider_id, metadata.get(&row.id)) {
            total += 1;
        }
    }
    Ok(total)
}

fn repair_sqlite_threads(
    conn: &Connection,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
    metadata: &BTreeMap<String, SessionMetadata>,
) -> Result<usize> {
    if !sqlite_threads_have_repair_columns(conn)? {
        return Ok(0);
    }
    let mut total = 0;
    let mut stmt = conn
        .prepare("SELECT id, model_provider, cwd, rollout_path FROM threads")
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite query failed: {source}"))
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok(SqliteThreadRow {
                id: row.get(0)?,
                model_provider: row.get(1)?,
                cwd: row.get(2)?,
                rollout_path: row.get(3)?,
            })
        })
        .map_err(|source| CompanionError::InvalidConfig(format!("SQLite query failed: {source}")))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|source| CompanionError::InvalidConfig(format!("SQLite row failed: {source}")))?;
    drop(stmt);

    for row in rows {
        let row_metadata = metadata.get(&row.id);
        if !sqlite_thread_needs_repair(&row, source_ids, target_provider_id, row_metadata) {
            continue;
        }
        let next_provider = if source_ids.contains(&row.model_provider) {
            target_provider_id.to_string()
        } else {
            row.model_provider.clone()
        };
        let next_cwd = merge_string_field(
            &row.cwd,
            row_metadata.and_then(|value| value.cwd.as_deref()),
        );
        let next_rollout_path = merge_string_field(
            &row.rollout_path,
            row_metadata.and_then(|value| value.rollout_path.as_deref()),
        );
        total += conn
            .execute(
                "UPDATE threads SET model_provider = ?, cwd = ?, rollout_path = ? WHERE id = ?",
                params![next_provider, next_cwd, next_rollout_path, row.id],
            )
            .map_err(|source| {
                CompanionError::InvalidConfig(format!("SQLite update failed: {source}"))
            })?;
    }
    Ok(total)
}

#[derive(Debug)]
struct SqliteThreadRow {
    id: String,
    model_provider: String,
    cwd: String,
    rollout_path: String,
}

fn sqlite_thread_needs_repair(
    row: &SqliteThreadRow,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
    metadata: Option<&SessionMetadata>,
) -> bool {
    if source_ids.contains(&row.model_provider) {
        return true;
    }
    if row.model_provider != target_provider_id {
        return false;
    }
    metadata.is_some_and(|metadata| {
        string_field_needs_merge(&row.cwd, metadata.cwd.as_deref())
            || string_field_needs_merge(&row.rollout_path, metadata.rollout_path.as_deref())
    })
}

fn string_field_needs_merge(current: &str, incoming: Option<&str>) -> bool {
    current.trim().is_empty() && incoming.is_some_and(|value| !value.trim().is_empty())
}

fn merge_string_field(current: &str, incoming: Option<&str>) -> String {
    if string_field_needs_merge(current, incoming) {
        incoming.unwrap_or_default().to_string()
    } else {
        current.to_string()
    }
}

fn sqlite_table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite schema failed: {source}"))
        })?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite schema failed: {source}"))
        })?;
    for value in columns {
        if value.map_err(|source| {
            CompanionError::InvalidConfig(format!("SQLite schema failed: {source}"))
        })? == column
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sqlite_threads_have_repair_columns(conn: &Connection) -> Result<bool> {
    for column in ["id", "model_provider", "cwd", "rollout_path"] {
        if !sqlite_table_has_column(conn, "threads", column)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn open_sqlite(path: &Path) -> Result<Connection> {
    Connection::open(path).map_err(|source| {
        CompanionError::InvalidConfig(format!(
            "failed to open SQLite at {}: {source}",
            path.display()
        ))
    })
}

fn rewrite_plugin_file(
    path: &Path,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
    backup_root: &mut Option<PathBuf>,
    codex_dir: &Path,
) -> Result<bool> {
    let text = fs::read_to_string(path).map_err(|source| CompanionError::io(path, source))?;
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        return Ok(false);
    };
    if rewrite_provider_fields(&mut value, source_ids, target_provider_id) {
        let backup_root = ensure_repair_backup_root(backup_root, codex_dir)?;
        backup_file(path, backup_root, codex_dir)?;
        let next = serde_json::to_string_pretty(&value)
            .map_err(|source| CompanionError::json(path, source))?;
        fs::write(path, format!("{next}\n")).map_err(|source| CompanionError::io(path, source))?;
        return Ok(true);
    }
    Ok(false)
}

fn run_repair_transaction<T>(
    codex_dir: &Path,
    mutate: impl FnOnce(&mut Option<PathBuf>) -> Result<T>,
) -> Result<(Option<PathBuf>, T)> {
    let mut backup_root = None;
    match mutate(&mut backup_root) {
        Ok(value) => {
            if backup_root.is_some() {
                if let Err(error) = cleanup_old_repair_backups(codex_dir, REPAIR_BACKUP_RETENTION) {
                    eprintln!("修复备份清理失败: {error}");
                }
            }
            Ok((backup_root, value))
        }
        Err(error) => {
            let Some(root) = backup_root.as_deref() else {
                return Err(error);
            };
            match restore_repair_backup(root, codex_dir) {
                Ok(()) => Err(CompanionError::InvalidConfig(format!(
                    "{error}；修复未完成，已从 {} 回滚已修改文件",
                    root.display()
                ))),
                Err(rollback_error) => {
                    // A later successful repair must not prune evidence needed for recovery.
                    let _ = atomic_write_private_file(
                        &root.join(REPAIR_ROLLBACK_FAILED_MARKER),
                        rollback_error.to_string().as_bytes(),
                    );
                    Err(CompanionError::InvalidConfig(format!(
                        "{error}；自动回滚也失败: {rollback_error}；备份位于 {}",
                        root.display()
                    )))
                }
            }
        }
    }
}

fn repair_backup_parent(codex_dir: &Path) -> PathBuf {
    codex_dir
        .join("backups")
        .join("codex-companion")
        .join("repair")
}

fn create_repair_backup_root(codex_dir: &Path) -> Result<PathBuf> {
    let parent = repair_backup_parent(codex_dir);
    fs::create_dir_all(&parent).map_err(|source| CompanionError::io(&parent, source))?;
    let timestamp = Local::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    for suffix in 0..1000 {
        let name = if suffix == 0 {
            timestamp.clone()
        } else {
            format!("{timestamp}-{suffix}")
        };
        let root = parent.join(name);
        match fs::create_dir(&root) {
            Ok(()) => return Ok(root),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(CompanionError::io(&root, source)),
        }
    }
    Err(CompanionError::InvalidConfig(
        "无法创建唯一的会话修复备份目录".to_string(),
    ))
}

fn ensure_repair_backup_root<'a>(
    backup_root: &'a mut Option<PathBuf>,
    codex_dir: &Path,
) -> Result<&'a Path> {
    if backup_root.is_none() {
        *backup_root = Some(create_repair_backup_root(codex_dir)?);
    }
    Ok(backup_root.as_deref().expect("repair backup root"))
}

fn restore_repair_backup(backup_root: &Path, codex_dir: &Path) -> Result<()> {
    repair_history::restore(backup_root, codex_dir)?;
    let mut files = WalkDir::new(backup_root)
        .into_iter()
        .filter_entry(|entry| {
            entry.path() != backup_root.join(repair_history::PATCH_DIR)
                && entry.path() != backup_root.join(sqlite_repair::SNAPSHOT_DIR)
                && entry.path() != backup_root.join(REPAIR_ROLLBACK_FAILED_MARKER)
        })
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect::<Vec<_>>();
    files.sort();
    for backup_path in files {
        let relative = backup_path.strip_prefix(backup_root).map_err(|source| {
            CompanionError::InvalidConfig(format!(
                "无法解析修复备份路径 {}: {source}",
                backup_path.display()
            ))
        })?;
        let target = codex_dir.join(relative);
        if target.is_dir() {
            fs::remove_dir_all(&target).map_err(|source| CompanionError::io(&target, source))?;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|source| CompanionError::io(parent, source))?;
        }
        fs::copy(&backup_path, &target)
            .map_err(|source| CompanionError::io(&backup_path, source))?;
    }
    Ok(())
}

fn cleanup_old_repair_backups(codex_dir: &Path, retain: usize) -> Result<()> {
    cleanup_repair_backups_with_limit(codex_dir, retain, REPAIR_BACKUP_MAX_BYTES)
}

fn legacy_repair_backup_directories(codex_dir: &Path) -> Result<Vec<PathBuf>> {
    let parent = codex_dir.join("backups/codex-companion");
    let entries = match fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(CompanionError::io(&parent, error)),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| CompanionError::io(&parent, source))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry
            .file_type()
            .map_err(|source| CompanionError::io(&path, source))?
            .is_dir()
            || name.len() != 15
            || chrono::NaiveDateTime::parse_from_str(&name, "%Y%m%d-%H%M%S").is_err()
            || !(path.join("sessions").is_dir() || path.join("archived_sessions").is_dir())
        {
            continue;
        }
        // Early repair snapshots shared the config-backup parent. Only recognize
        // their known history layout; any config/auth or unknown item protects it.
        let mut history_only = true;
        for child in fs::read_dir(&path).map_err(|source| CompanionError::io(&path, source))? {
            let child = child.map_err(|source| CompanionError::io(&path, source))?;
            let name = child.file_name();
            let name = name.to_string_lossy();
            if !matches!(
                name.as_ref(),
                "sessions"
                    | "archived_sessions"
                    | "state_5.sqlite"
                    | "session_index.jsonl"
                    | "history_repair_backups"
            ) && !name.starts_with("backup-")
            {
                history_only = false;
                break;
            }
        }
        if history_only {
            directories.push(path);
        }
    }
    Ok(directories)
}

fn cleanup_repair_backups_with_limit(
    codex_dir: &Path,
    retain: usize,
    max_bytes: u64,
) -> Result<()> {
    let parent = repair_backup_parent(codex_dir);
    let entries = match fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(CompanionError::io(&parent, error)),
    };
    let mut directories = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|file_type| file_type.is_dir())
                .map(|_| entry.path())
        })
        .filter(|path| !path.join(REPAIR_ROLLBACK_FAILED_MARKER).exists())
        .collect::<Vec<_>>();
    directories.extend(legacy_repair_backup_directories(codex_dir)?);
    let marker = read_companion_state(codex_dir).or_else(|| {
        fs::read_to_string(codex_dir.join("config.toml"))
            .ok()
            .and_then(|text| text.parse::<DocumentMut>().ok())
            .and_then(|doc| CompanionConfigMarker::from_legacy_doc(&doc))
    });
    if let Some(marker) = marker {
        let protected = [
            marker.backup_root,
            marker.config_backup,
            marker.auth_backup,
            marker.model_catalog_backup,
            marker.auth_write_snapshot,
        ]
        .into_iter()
        .flatten()
        .map(|path| resolve_codex_relative(codex_dir, &path))
        .map(|path| path.canonicalize().unwrap_or(path))
        .collect::<Vec<_>>();
        directories.retain(|path| {
            let path = path.canonicalize().unwrap_or_else(|_| path.clone());
            !protected
                .iter()
                .any(|protected| protected.starts_with(&path))
        });
    }
    directories.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    let mut sizes = Vec::new();
    for path in &directories {
        let mut bytes = 0u64;
        for entry in WalkDir::new(path) {
            let entry = entry.map_err(|error| CompanionError::InvalidConfig(error.to_string()))?;
            if entry.file_type().is_file() {
                bytes = bytes.saturating_add(
                    fs::metadata(entry.path())
                        .map_err(|source| CompanionError::io(entry.path(), source))?
                        .len(),
                );
            }
        }
        sizes.push(bytes);
    }
    let mut total: u64 = sizes.iter().sum();
    let count = directories.len();
    for (index, (path, size)) in directories.into_iter().zip(sizes).enumerate() {
        let remaining = count - index;
        // Always retain the latest recovery point, even when it alone exceeds the budget.
        if remaining <= 1 || (remaining <= retain && total <= max_bytes) {
            break;
        }
        fs::remove_dir_all(&path).map_err(|source| CompanionError::io(&path, source))?;
        total = total.saturating_sub(size);
    }
    Ok(())
}

fn rewrite_provider_fields(
    value: &mut Value,
    source_ids: &BTreeSet<String>,
    target_provider_id: &str,
) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, child) in map.iter_mut() {
                if is_provider_field_key(key) {
                    if let Some(current) = child.as_str() {
                        if source_ids.contains(current) {
                            *child = Value::String(target_provider_id.to_string());
                            changed = true;
                            continue;
                        }
                    }
                }
                changed |= rewrite_provider_fields(child, source_ids, target_provider_id);
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed = rewrite_provider_fields(item, source_ids, target_provider_id) || changed;
            }
            changed
        }
        _ => false,
    }
}

fn is_provider_field_key(key: &str) -> bool {
    matches!(
        key,
        "provider" | "provider_id" | "providerId" | "model_provider" | "modelProvider"
    )
}

fn create_backup_root(codex_dir: &Path) -> Result<PathBuf> {
    let timestamp = Local::now().format("%Y%m%d-%H%M%S-%9f").to_string();
    let root = codex_dir
        .join("backups")
        .join("codex-companion")
        .join(timestamp);
    fs::create_dir_all(&root).map_err(|source| CompanionError::io(&root, source))?;
    Ok(root)
}

fn backup_file(path: &Path, backup_root: &Path, codex_dir: &Path) -> Result<()> {
    backup_file_to_root(path, backup_root, codex_dir)?;
    Ok(())
}

fn backup_file_to_root(
    path: &Path,
    backup_root: &Path,
    codex_dir: &Path,
) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let relative = path.strip_prefix(codex_dir).unwrap_or(path);
    let target = backup_root.join(relative);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|source| CompanionError::io(parent, source))?;
    }
    fs::copy(path, &target).map_err(|source| CompanionError::io(path, source))?;
    Ok(Some(path_relative_to_codex_dir(&target, codex_dir)))
}

fn path_relative_to_codex_dir(path: &Path, codex_dir: &Path) -> String {
    path.strip_prefix(codex_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn resolve_codex_relative(codex_dir: &Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        codex_dir.join(path)
    }
}

/// Resolves an existing Companion-managed artifact only when its canonical
/// target remains inside the canonical Codex directory. Markers are persisted
/// data, so a lexical `starts_with` check is insufficient: both `..` segments
/// and symlinks can otherwise redirect a later OAuth mirror write elsewhere.
fn canonical_existing_path_within_codex_dir(codex_dir: &Path, path: &Path) -> Option<PathBuf> {
    let canonical_codex_dir = codex_dir.canonicalize().ok()?;
    let canonical_path = path.canonicalize().ok()?;
    (canonical_path.is_file() && canonical_path.starts_with(canonical_codex_dir))
        .then_some(canonical_path)
}

// Native Codex permission-profile reloads require absolute paths. A Windows
// configuration consumed by WSL must keep a path meaningful to its Linux reader.
fn managed_catalog_config_pointer(codex_dir: &Path, doc: &DocumentMut, windows: bool) -> String {
    let path = managed_model_catalog_path(codex_dir);
    let text = path.to_string_lossy();
    let wsl = windows
        && doc
            .get("desktop")
            .and_then(|v| v.get("runCodexInWindowsSubsystemForLinux"))
            .and_then(Item::as_bool)
            == Some(true);
    if wsl || text.starts_with(r"\\") || text.starts_with("//") || !path.is_absolute() {
        MANAGED_MODEL_CATALOG_FILENAME.to_owned()
    } else {
        text.into_owned()
    }
}

fn managed_model_catalog_pointer(codex_dir: &Path, value: &str) -> bool {
    let pointer = Path::new(value);
    pointer == Path::new(MANAGED_MODEL_CATALOG_FILENAME)
        || (pointer.is_absolute() && pointer == managed_model_catalog_path(codex_dir))
}

fn write_config_and_state_with_auth_rollback(
    config_path: &Path,
    doc: &DocumentMut,
    marker: &CompanionConfigMarker,
    auth_rollback: &AuthRollback,
    model_catalog_rollback: &ConfigRollback,
    codex_dir: &Path,
) -> Result<()> {
    let config_rollback = match ConfigRollback::capture(config_path) {
        Ok(rollback) => rollback,
        Err(error) => {
            let auth_error = auth_rollback.restore(codex_dir).err();
            let catalog_error = model_catalog_rollback
                .restore(&managed_model_catalog_path(codex_dir))
                .err();
            if let Some(rollback_error) = auth_error.or(catalog_error) {
                return Err(CompanionError::InvalidConfig(format!(
                    "准备写入 Codex 配置失败: {error}；回滚安装状态也失败: {rollback_error}"
                )));
            }
            return Err(error);
        }
    };
    let state_path = companion_state_path(codex_dir);
    let state_rollback = match ConfigRollback::capture(&state_path) {
        Ok(rollback) => rollback,
        Err(error) => {
            let auth_error = auth_rollback.restore(codex_dir).err();
            let catalog_error = model_catalog_rollback
                .restore(&managed_model_catalog_path(codex_dir))
                .err();
            if let Some(rollback_error) = auth_error.or(catalog_error) {
                return Err(CompanionError::InvalidConfig(format!(
                    "准备写入 Companion 管理状态失败: {error}；回滚安装状态也失败: {rollback_error}"
                )));
            }
            return Err(error);
        }
    };
    if let Err(source) = fs::write(config_path, doc.to_string()) {
        let write_error = CompanionError::io(config_path, source);
        let auth_error = auth_rollback.restore(codex_dir).err();
        let catalog_error = model_catalog_rollback
            .restore(&managed_model_catalog_path(codex_dir))
            .err();
        if let Some(rollback_error) = auth_error.or(catalog_error) {
            return Err(CompanionError::InvalidConfig(format!(
                "写入 Codex config.toml 失败: {write_error}；回滚安装状态也失败: {rollback_error}"
            )));
        }
        return Err(write_error);
    }
    if let Err(write_error) = write_companion_state(codex_dir, marker) {
        let config_error = config_rollback.restore(config_path).err();
        let auth_error = auth_rollback.restore(codex_dir).err();
        let state_error = state_rollback.restore(&state_path).err();
        let catalog_error = model_catalog_rollback
            .restore(&managed_model_catalog_path(codex_dir))
            .err();
        if let Some(rollback_error) = config_error
            .or(auth_error)
            .or(state_error)
            .or(catalog_error)
        {
            return Err(CompanionError::InvalidConfig(format!(
                "写入 Companion 管理状态失败: {write_error}；回滚配置时也失败: {rollback_error}"
            )));
        }
        return Err(write_error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_companion_core::ProviderAccountInfo;

    fn api_key_provider(
        auth_ref: Option<String>,
        direct_auth_ref: Option<String>,
    ) -> ProviderConfig {
        ProviderConfig {
            id: "openrouter".to_string(),
            name: "OpenRouter".to_string(),
            kind: codex_companion_core::ProviderKind::OpenAiCompatible,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            websocket_url: None,
            auth_ref,
            direct_auth_ref,
            model_map: Default::default(),
            priority: 100,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        }
    }

    fn official_provider(auth_path: &Path) -> ProviderConfig {
        ProviderConfig {
            id: "official-account".to_string(),
            name: "Official Account".to_string(),
            kind: ProviderKind::OfficialCodex,
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            websocket_url: None,
            auth_ref: Some(format!("file:{}", auth_path.display())),
            direct_auth_ref: None,
            model_map: Default::default(),
            priority: 50,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        }
    }

    #[test]
    fn codex_install_snapshot_restores_config_auth_and_managed_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("config.toml");
        let auth_path = temp.path().join("auth.json");
        let state_path = companion_state_path(temp.path());
        let model_catalog_path = managed_model_catalog_path(temp.path());
        fs::write(&config_path, "model_provider = \"openai\"\n").expect("config");
        fs::write(&auth_path, b"original-auth").expect("auth");
        fs::write(&model_catalog_path, b"original-catalog").expect("catalog");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600))
                .expect("private auth permissions");
        }
        let snapshot = CodexInstallSnapshot::capture(temp.path()).expect("snapshot");

        fs::write(&config_path, "model_provider = \"codex-companion\"\n").expect("new config");
        fs::write(&auth_path, b"changed-auth").expect("new auth");
        fs::write(&model_catalog_path, b"changed-catalog").expect("new catalog");
        fs::create_dir_all(state_path.parent().expect("state parent")).expect("state dir");
        fs::write(&state_path, b"managed-state").expect("state");

        snapshot.restore().expect("restore snapshot");

        assert_eq!(
            fs::read_to_string(config_path).expect("restored config"),
            "model_provider = \"openai\"\n"
        );
        assert_eq!(
            fs::read(auth_path).expect("restored auth"),
            b"original-auth"
        );
        assert_eq!(
            fs::read(model_catalog_path).expect("restored catalog"),
            b"original-catalog"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(temp.path().join("auth.json"))
                    .expect("auth metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(!state_path.exists());
    }

    fn migrate_external_state_to_legacy_marker(
        codex_dir: &Path,
        update: impl FnOnce(&mut CompanionConfigMarker),
    ) {
        let mut marker = read_companion_state(codex_dir).expect("external managed state");
        update(&mut marker);
        remove_companion_state(codex_dir).expect("remove external managed state");
        let config_path = codex_dir.join("config.toml");
        let mut doc = fs::read_to_string(&config_path)
            .expect("config")
            .parse::<DocumentMut>()
            .expect("config TOML");
        doc[COMPANION_MARKER_TABLE]["managed"] = value(true);
        doc[COMPANION_MARKER_TABLE]["version"] = value(marker.version);
        doc[COMPANION_MARKER_TABLE]["backup_root"] =
            value(marker.backup_root.expect("backup root"));
        doc[COMPANION_MARKER_TABLE]["previous_config_exists"] =
            value(marker.previous_config_exists);
        doc[COMPANION_MARKER_TABLE]["previous_auth_exists"] = value(marker.previous_auth_exists);
        doc[COMPANION_MARKER_TABLE]["previous_model_catalog_exists"] =
            value(marker.previous_model_catalog_exists);
        for (key, field) in [
            ("config_backup", marker.config_backup),
            ("auth_backup", marker.auth_backup),
            ("model_catalog_backup", marker.model_catalog_backup),
            ("previous_model_provider", marker.previous_model_provider),
            ("target_provider", marker.target_provider),
            ("install_kind", marker.install_kind),
            ("token_source", marker.token_source),
            ("auth_write_hash", marker.auth_write_hash),
            ("auth_write_snapshot", marker.auth_write_snapshot),
            (
                "official_auth_provider_id",
                marker.official_auth_provider_id,
            ),
            ("model_catalog_write_hash", marker.model_catalog_write_hash),
            ("written_at", marker.written_at),
        ] {
            if let Some(field) = field {
                doc[COMPANION_MARKER_TABLE][key] = value(field);
            }
        }
        doc[COMPANION_MARKER_TABLE]["config_hash"] = value("");
        let hash = config_doc_hash(&doc);
        doc[COMPANION_MARKER_TABLE]["config_hash"] = value(hash);
        fs::write(config_path, doc.to_string()).expect("legacy config");
    }

    #[test]
    fn install_without_explicit_models_preserves_the_official_catalog() {
        let temp = tempfile::tempdir().expect("tempdir");
        let relay = RelayConfig::default();
        let status =
            install_companion_provider(Some(temp.path().to_path_buf()), &relay).expect("install");
        assert!(status.installed);
        let text = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(text.contains("model_provider = \"codex-companion\""));
        assert!(text.contains("name = \"本地代理\""));
        assert!(text.contains("base_url = \"http://127.0.0.1:17687/v1\""));
        assert!(!text.contains("model_catalog_json"));
        assert!(!managed_model_catalog_path(temp.path()).exists());
    }

    #[test]
    fn install_reclaims_model_settings_when_managed_provider_is_no_longer_active() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("models_cache.json"),
            serde_json::json!({
                "models": [
                    {"slug": "gpt-official", "visibility": "list"},
                    {"slug": "gpt-hidden", "visibility": "hide"}
                ]
            })
            .to_string(),
        )
        .expect("official model cache");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-official\"\n",
        )
        .expect("initial config");
        install_companion_provider_with_token_source_and_models(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-old-companion".to_string()],
        )
        .expect("initial Companion install");
        assert!(managed_model_catalog_path(temp.path()).is_file());

        fs::write(
            temp.path().join("user-model-catalog.json"),
            br#"{"models":[{"slug":"gpt-custom"}]}"#,
        )
        .expect("user catalog");
        let user_config = r#"model_provider = "custom"
model = "gpt-custom"
model_reasoning_effort = "max"
model_catalog_json = "user-model-catalog.json"

[model_providers.custom]
name = "Custom OpenAI Provider"
base_url = "https://example.com/v1"
wire_api = "responses"
"#;
        fs::write(temp.path().join("config.toml"), user_config).expect("user config change");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("install");

        let installed = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(installed.contains("model_provider = \"codex-companion\""));
        assert!(installed.contains("model = \"gpt-custom\""));
        assert!(installed.contains("model_reasoning_effort = \"max\""));
        assert!(!installed.contains("model_catalog_json"));
        assert!(temp.path().join("user-model-catalog.json").is_file());
        assert!(!managed_model_catalog_path(temp.path()).exists());
        assert!(read_companion_state(temp.path())
            .expect("managed state")
            .model_catalog_write_hash
            .is_none());

        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");
        let restored =
            fs::read_to_string(temp.path().join("config.toml")).expect("restored config");
        assert!(restored.contains("model_provider = \"custom\""));
        assert!(restored.contains("model = \"gpt-custom\""));
        assert!(restored.contains("model_catalog_json = \"user-model-catalog.json\""));
        assert!(restored.contains("Custom OpenAI Provider"));
        assert!(temp.path().join("user-model-catalog.json").is_file());
    }

    #[test]
    fn catalog_pointer_respects_native_permissions_and_wsl_reader() {
        let temp = tempfile::tempdir().unwrap();
        let doc = "[desktop]\nrunCodexInWindowsSubsystemForLinux = true"
            .parse::<DocumentMut>()
            .unwrap();
        assert_eq!(
            managed_catalog_config_pointer(temp.path(), &doc, true),
            MANAGED_MODEL_CATALOG_FILENAME
        );
        assert!(Path::new(&managed_catalog_config_pointer(temp.path(), &doc, false)).is_absolute());
        assert_eq!(
            managed_catalog_config_pointer(
                Path::new(r"\\wsl.localhost\Ubuntu\home\user\.codex"),
                &DocumentMut::new(),
                true
            ),
            MANAGED_MODEL_CATALOG_FILENAME
        );
        assert_eq!(
            managed_catalog_config_pointer(Path::new("relative"), &DocumentMut::new(), false),
            MANAGED_MODEL_CATALOG_FILENAME
        );
    }

    #[test]
    fn install_writes_a_catalog_for_explicit_models() {
        let temp = tempfile::tempdir().expect("tempdir");
        install_companion_provider_with_token_source_and_models(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-5.6-sol".to_string(), "gpt-5.6-terra".to_string()],
        )
        .expect("install");

        let text = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        let doc = text.parse::<DocumentMut>().unwrap();
        assert_eq!(
            doc["model_catalog_json"].as_str(),
            managed_model_catalog_path(temp.path()).to_str()
        );
        let catalog = read_json_value(&managed_model_catalog_path(temp.path()))
            .expect("managed model catalog");
        assert_eq!(catalog["models"][0]["slug"], "gpt-5.6-sol");
        assert_eq!(catalog["models"][1]["slug"], "gpt-5.6-terra");
        assert!(catalog["models"][0]["supported_reasoning_levels"]
            .as_array()
            .expect("reasoning levels")
            .iter()
            .any(|level| level["effort"] == "ultra"));
    }

    #[test]
    fn uninstall_restores_previous_model_catalog_pointer_and_contents() {
        let temp = tempfile::tempdir().expect("tempdir");
        let catalog_path = managed_model_catalog_path(temp.path());
        fs::write(&catalog_path, b"user-catalog").expect("user catalog");
        fs::write(
            temp.path().join("config.toml"),
            format!(
                "model_provider = \"openai\"\nmodel_catalog_json = \"{}\"\n",
                MANAGED_MODEL_CATALOG_FILENAME
            ),
        )
        .expect("config");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-5.6-sol".to_string()],
            None,
            false,
        )
        .expect("install");
        assert!(outcome.managed_model_catalog);
        assert_ne!(
            fs::read(&catalog_path).expect("managed catalog"),
            b"user-catalog"
        );

        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");

        assert_eq!(
            fs::read(&catalog_path).expect("restored catalog"),
            b"user-catalog"
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains(&format!(
            "model_catalog_json = \"{}\"",
            MANAGED_MODEL_CATALOG_FILENAME
        )));
    }

    #[test]
    fn empty_models_remove_a_catalog_managed_by_an_older_install() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model = \"gpt-5.6-sol\"\nmodel_provider = \"openai\"\n",
        )
        .expect("config");

        let first = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-5.6-sol".to_string()],
            None,
            false,
        )
        .expect("old-style install");
        assert!(first.managed_model_catalog);
        assert!(managed_model_catalog_path(temp.path()).is_file());

        let repaired = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            false,
        )
        .expect("repair install");

        assert!(!repaired.managed_model_catalog);
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(!config.contains("model_catalog_json"));
        assert!(!managed_model_catalog_path(temp.path()).exists());
        assert!(read_companion_state(temp.path())
            .expect("managed state")
            .model_catalog_write_hash
            .is_none());
    }

    #[test]
    fn managed_catalog_detection_does_not_claim_a_user_modified_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-5.6-sol".to_string()],
            None,
            false,
        )
        .expect("managed catalog install");
        assert!(
            companion_managed_model_catalog_is_active(temp.path()).expect("managed catalog state")
        );

        fs::write(
            managed_model_catalog_path(temp.path()),
            br#"{"models":[{"slug":"user-model"}]}"#,
        )
        .expect("user catalog edit");

        assert!(!companion_managed_model_catalog_is_active(temp.path())
            .expect("user-owned catalog state"));
        assert!(
            !companion_model_catalog_needs_refresh(temp.path(), &["gpt-6.1-terra".into()]).unwrap()
        );
    }

    #[test]
    fn discovered_models_refresh_missing_and_outdated_managed_catalogs() {
        let temp = tempfile::tempdir().unwrap();
        let models = vec!["gpt-6.1-sol".into(), "gpt-6.1-terra".into()];
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            true,
        )
        .unwrap();
        assert!(companion_model_catalog_needs_refresh(temp.path(), &models).unwrap());
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &models[..1],
            None,
            true,
        )
        .unwrap();
        assert!(companion_model_catalog_needs_refresh(temp.path(), &models).unwrap());
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &models,
            None,
            true,
        )
        .unwrap();
        assert!(!companion_model_catalog_needs_refresh(temp.path(), &models).unwrap());
        assert!(!companion_model_catalog_needs_refresh(temp.path(), &[]).unwrap());
        fs::remove_file(managed_model_catalog_path(temp.path())).unwrap();
        assert!(companion_model_catalog_needs_refresh(temp.path(), &models).unwrap());
        fs::write(
            temp.path().join("config.toml"),
            "model_catalog_json = \"my-models.json\"\n",
        )
        .unwrap();
        assert!(!companion_model_catalog_needs_refresh(temp.path(), &models).unwrap());
    }

    #[test]
    fn install_preserves_user_owned_model_catalog() {
        let temp = tempfile::tempdir().expect("tempdir");
        let user_catalog_path = temp.path().join("my-model-catalog.json");
        fs::write(&user_catalog_path, b"user-catalog").expect("user catalog");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\nmodel_catalog_json = \"my-model-catalog.json\"\n",
        )
        .expect("config");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            false,
        )
        .expect("install");
        assert!(!outcome.managed_model_catalog);

        let installed = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(installed.contains("model_catalog_json = \"my-model-catalog.json\""));
        assert_eq!(
            fs::read(&user_catalog_path).expect("user catalog"),
            b"user-catalog"
        );
        assert!(!managed_model_catalog_path(temp.path()).exists());

        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");

        let restored = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(restored.contains("model_catalog_json = \"my-model-catalog.json\""));
        assert_eq!(
            fs::read(&user_catalog_path).expect("user catalog"),
            b"user-catalog"
        );
    }

    #[test]
    fn install_preserves_user_catalog_with_managed_filename_in_a_subdirectory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let custom_dir = temp.path().join("custom");
        fs::create_dir_all(&custom_dir).expect("custom directory");
        let user_catalog_path = custom_dir.join(MANAGED_MODEL_CATALOG_FILENAME);
        fs::write(&user_catalog_path, b"user-catalog").expect("user catalog");
        let pointer = format!("custom/{MANAGED_MODEL_CATALOG_FILENAME}");
        fs::write(
            temp.path().join("config.toml"),
            format!("model_provider = \"openai\"\nmodel_catalog_json = \"{pointer}\"\n"),
        )
        .expect("config");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("install");

        let installed = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(installed.contains(&format!("model_catalog_json = \"{pointer}\"")));
        assert_eq!(
            fs::read(&user_catalog_path).expect("user catalog"),
            b"user-catalog"
        );
        assert!(!managed_model_catalog_path(temp.path()).exists());

        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");

        let restored = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(restored.contains(&format!("model_catalog_json = \"{pointer}\"")));
        assert_eq!(
            fs::read(&user_catalog_path).expect("user catalog"),
            b"user-catalog"
        );
    }

    #[test]
    fn relay_install_backs_up_and_uninstall_restores_previous_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n",
        )
        .expect("config");
        let relay = RelayConfig::default();

        install_companion_provider(Some(temp.path().to_path_buf()), &relay).expect("install");

        let installed = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(
            installed.contains("[model_providers.codex-companion]"),
            "{installed}"
        );
        assert!(!installed.contains("codex_companion"));
        let marker = read_companion_state(temp.path()).expect("external managed state");
        assert_eq!(marker.previous_model_provider.as_deref(), Some("openai"));
        assert!(marker
            .config_backup
            .as_deref()
            .is_some_and(|path| path.starts_with("backups/codex-companion/")));

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("uninstall restores");

        assert!(!status.installed);
        assert_eq!(status.model_provider.as_deref(), Some("openai"));
        let restored = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(restored.contains("model_provider = \"openai\""));
        assert!(!restored.contains("codex_companion ="));
        assert!(!restored.contains("codex-companion"));
    }

    #[test]
    fn uninstall_allows_legacy_companion_config_without_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"codex-companion\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\n[model_providers.codex-companion]\nname = \"本地代理\"\nbase_url = \"http://127.0.0.1:17687/v1\"\nwire_api = \"responses\"\n",
        )
        .expect("config");

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("legacy uninstall should clean companion provider");

        assert!(!status.installed);
        assert_eq!(status.model_provider.as_deref(), Some("openai"));
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openai\""));
        assert!(!config.contains("[model_providers.codex-companion]"));
        assert!(!config.contains("codex_companion ="));
    }

    #[test]
    fn uninstall_without_marker_removes_only_legacy_companion_table() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n\n[model_providers.openai]\nname = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\n[model_providers.codex-companion]\nname = \"本地代理\"\nbase_url = \"http://127.0.0.1:17687/v1\"\nwire_api = \"responses\"\n",
        )
        .expect("config");

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("legacy companion table should be removed conservatively");

        assert!(!status.installed);
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(!config.contains("[model_providers.codex-companion]"));
        assert!(config.contains("model_provider = \"openai\""));
        assert!(config.contains("[model_providers.openai]"));
    }

    #[test]
    fn uninstall_preserves_user_config_changed_after_install() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("config");
        let relay = RelayConfig::default();
        install_companion_provider(Some(temp.path().to_path_buf()), &relay).expect("install");
        let mut config = fs::read_to_string(temp.path().join("config.toml"))
            .expect("config")
            .parse::<DocumentMut>()
            .expect("config TOML");
        config["model"] = value("manual-change");
        fs::write(temp.path().join("config.toml"), config.to_string()).expect("config");

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("manual drift should be merged during uninstall");

        assert!(!status.installed);
        let current = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(current.contains("model = \"manual-change\""));
        assert!(current.contains("model_provider = \"openai\""));
        assert!(!current.contains("codex_companion ="));
        assert!(!current.contains("codex-companion"), "{current}");
    }

    #[test]
    fn reinstall_preserves_user_config_changed_after_install() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("config");
        let relay = RelayConfig::default();
        install_companion_provider(Some(temp.path().to_path_buf()), &relay).expect("install");
        let mut config = fs::read_to_string(temp.path().join("config.toml"))
            .expect("config")
            .parse::<DocumentMut>()
            .expect("config TOML");
        config["model"] = value("user-selected-model");
        fs::write(temp.path().join("config.toml"), config.to_string()).expect("config");

        install_companion_provider(Some(temp.path().to_path_buf()), &relay)
            .expect("manual drift should be merged during reinstall");

        let current = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(current.contains("model = \"user-selected-model\""));
        assert!(current.contains("model_provider = \"codex-companion\""));
        assert!(current.contains("[model_providers.codex-companion]"));
        assert!(!current.contains("codex_companion"));
    }

    #[test]
    fn uninstall_preserves_user_selected_provider_after_install() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("config");
        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("install");
        let mut config = fs::read_to_string(temp.path().join("config.toml"))
            .expect("managed config")
            .parse::<DocumentMut>()
            .expect("managed config TOML");
        config["model_provider"] = value("user-provider");
        config["model_providers"]["user-provider"]["name"] = value("User Provider");
        config["model_providers"]["user-provider"]["base_url"] = value("https://example.test/v1");
        fs::write(temp.path().join("config.toml"), config.to_string()).expect("config");

        uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("user-selected provider should be preserved");

        let current = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(current.contains("model_provider = \"user-provider\""));
        assert!(current.contains("User Provider"));
        assert!(!current.contains("codex-companion"), "{current}");
        assert!(!current.contains("codex_companion ="));
    }

    #[test]
    fn relay_install_preserves_existing_auth_json() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "refresh_token": "refresh-token",
                "chatgpt_account_id": "account-id"
            }
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");

        let status =
            install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
                .expect("install");

        assert!(status.message.contains("Token source"));
        let auth = fs::read_to_string(temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth, original_auth);
    }

    #[test]
    fn relay_install_records_selected_token_source_override() {
        let temp = tempfile::tempdir().expect("tempdir");
        let status = install_companion_provider_with_token_source(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            Some("Companion relay injection from provider OpenRouter"),
        )
        .expect("install");

        assert!(status
            .message
            .contains("Companion relay injection from provider OpenRouter"));
        let marker = read_companion_state(temp.path()).expect("external managed state");
        assert_eq!(
            marker.token_source.as_deref(),
            Some("Companion relay injection from provider OpenRouter")
        );
    }

    #[test]
    fn direct_api_key_preserves_oauth_tokens_and_warns() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {
                    "refresh_token": "refresh-token",
                    "chatgpt_account_id": "account-id"
                }
            })
            .to_string(),
        )
        .expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = ProviderConfig {
            id: "openrouter".to_string(),
            name: "OpenRouter".to_string(),
            kind: codex_companion_core::ProviderKind::OpenAiCompatible,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            websocket_url: None,
            auth_ref: Some(format!("file:{}", auth_path.display())),
            direct_auth_ref: None,
            model_map: Default::default(),
            priority: 100,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        };

        let status = install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");

        assert!(status.message.contains("warning: direct API key mode"));
        let auth = fs::read_to_string(temp.path().join("auth.json")).expect("auth");
        assert!(auth.contains("\"OPENAI_API_KEY\": \"sk-test\""));
        assert!(auth.contains("\"refresh_token\": \"refresh-token\""));
        assert!(auth.contains("\"chatgpt_account_id\": \"account-id\""));
        let marker = read_companion_state(temp.path()).expect("external managed state");
        assert!(marker
            .auth_backup
            .as_deref()
            .is_some_and(|path| path.starts_with("backups/codex-companion/")));
        assert!(marker.auth_write_hash.is_some());
    }

    #[test]
    fn preserve_official_auth_moves_third_party_api_key_into_provider_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": "sk-existing",
            "tokens": {
                "access_token": "access-token",
                "refresh_token": "refresh-token"
            }
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);

        let status = install_direct_provider_with_options(
            Some(temp.path().to_path_buf()),
            &provider,
            DirectInstallOptions {
                preserve_official_codex_auth: true,
            },
        )
        .expect("preserve setting should use config-only auth");

        assert!(status
            .message
            .contains("provider-scoped experimental_bearer_token"));
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            original_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openrouter\""));
        assert!(config.contains("experimental_bearer_token = \"sk-test\""));
        assert!(config.contains("show-ultra-in-model-picker-slider = true"));
        assert!(!config.contains("auth_write_hash = \""));
    }

    #[test]
    fn preserved_third_party_after_official_relay_keeps_official_oauth_unchanged() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "[desktop]\ntheme = \"dark\"\nenabled-reasoning-efforts = [\"high\"]\n",
        )
        .expect("config");
        fs::write(
            temp.path().join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-before-official"}"#,
        )
        .expect("initial auth");
        let official_auth_path = temp.path().join("official-auth.json");
        fs::write(
            &official_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh",
                    "chatgpt_account_id": "official-account-id"
                }
            })
            .to_string(),
        )
        .expect("official auth");
        let official = official_provider(&official_auth_path);
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&official),
            false,
        )
        .expect("activate official relay");
        let official_live_auth = fs::read(temp.path().join("auth.json")).expect("live oauth");

        let third_party_auth_path = temp.path().join("third-party-auth.json");
        fs::write(&third_party_auth_path, r#"{"api_key":"sk-third-party"}"#)
            .expect("third-party auth");
        let third_party = api_key_provider(
            Some(format!("file:{}", third_party_auth_path.display())),
            None,
        );
        install_direct_provider_with_options(
            Some(temp.path().to_path_buf()),
            &third_party,
            DirectInstallOptions {
                preserve_official_codex_auth: true,
            },
        )
        .expect("activate preserved third-party provider");

        assert_eq!(
            fs::read(temp.path().join("auth.json")).expect("preserved oauth"),
            official_live_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(
            config.contains("model_provider = \"openrouter\""),
            "{config}"
        );
        assert!(
            config.contains("experimental_bearer_token = \"sk-third-party\""),
            "{config}"
        );
        let doc = config.parse::<DocumentMut>().expect("config toml");
        let desktop = doc["desktop"].as_table().expect("desktop table");
        assert_eq!(desktop["theme"].as_str(), Some("dark"));
        assert_eq!(
            desktop["show-ultra-in-model-picker-slider"].as_bool(),
            Some(true)
        );
        let efforts = desktop["enabled-reasoning-efforts"]
            .as_array()
            .expect("reasoning efforts");
        assert_eq!(
            efforts
                .iter()
                .filter_map(|effort| effort.as_str())
                .collect::<Vec<_>>(),
            vec!["high", "ultra"]
        );
    }

    #[test]
    fn relay_keeps_live_login_when_selected_provider_has_older_credentials() {
        let temp = tempfile::tempdir().expect("tempdir");
        let live = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"new-access","refresh_token":"new-refresh","account_id":"desktop-account","id_token":"new-id"}}"#;
        fs::write(temp.path().join("auth.json"), live).expect("live login");
        let source = temp.path().join("official-auth.json");
        fs::write(&source, r#"{"tokens":{"access_token":"old-access","refresh_token":"old-refresh","account_id":"desktop-account","id_token":"old-id"}}"#).expect("saved login");
        let provider = official_provider(&source);
        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("relay install");
        assert!(outcome.official_auth.ready);
        assert!(!outcome.official_auth.changed);
        assert!(outcome.official_auth.source_provider_id.is_none());
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("preserved login"),
            live
        );
        assert!(
            !sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("sync")
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("login after sync"),
            live
        );
    }

    #[test]
    fn relay_reinstall_keeps_official_oauth_unchanged() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-before-official"}"#,
        )
        .expect("initial auth");
        let official_auth_path = temp.path().join("official-auth.json");
        fs::write(
            &official_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh",
                    "chatgpt_account_id": "official-account-id"
                }
            })
            .to_string(),
        )
        .expect("official auth");
        let official = official_provider(&official_auth_path);
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&official),
            false,
        )
        .expect("activate official relay");
        let official_live_auth = fs::read(temp.path().join("auth.json")).expect("live oauth");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("activate relay");

        assert_eq!(
            fs::read(temp.path().join("auth.json")).expect("preserved oauth"),
            official_live_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(
            config.contains("model_provider = \"codex-companion\""),
            "{config}"
        );
    }

    #[test]
    fn official_relay_clears_stale_api_key_auth_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-before-official"}"#,
        )
        .expect("initial auth");
        let official_auth_path = temp.path().join("official-auth.json");
        fs::write(
            &official_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh"
                }
            })
            .to_string(),
        )
        .expect("official auth");

        let official = official_provider(&official_auth_path);
        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&official),
            false,
        )
        .expect("activate official relay");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("live oauth");
        assert_eq!(auth["auth_mode"], CODEX_CHATGPT_AUTH_MODE, "{auth}");
        assert_eq!(auth["OPENAI_API_KEY"], Value::Null);
        assert_eq!(auth["tokens"]["access_token"], "official-access");
    }

    #[test]
    fn relay_auth_restore_is_repeatable_and_uninstall_restores_api_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\ncli_auth_credentials_store = \"keyring\"\n\n[desktop]\ntheme = \"dark\"\nenabled-reasoning-efforts = [\"high\"]\n",
        )
        .expect("initial config");
        let original_auth = serde_json::json!({
            "auth_mode": "apikey",
            "OPENAI_API_KEY": "sk-third-party"
        });
        fs::write(
            temp.path().join("auth.json"),
            serde_json::to_vec_pretty(&original_auth).expect("serialize auth"),
        )
        .expect("api key auth");
        let official_auth_path = temp.path().join("official-auth.json");
        fs::write(
            &official_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh",
                    "chatgpt_account_id": "official-account-id"
                }
            })
            .to_string(),
        )
        .expect("official auth");
        let provider = official_provider(&official_auth_path);

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("restore official OAuth");
        let status = outcome.official_auth;

        assert!(status.ready);
        assert!(status.changed);
        assert_eq!(
            status.source_provider_id.as_deref(),
            Some("official-account")
        );
        let auth = read_json_value(&temp.path().join("auth.json")).expect("live auth");
        assert_eq!(auth["auth_mode"], CODEX_CHATGPT_AUTH_MODE);
        assert_eq!(auth["OPENAI_API_KEY"], Value::Null);
        assert_eq!(auth["tokens"]["access_token"], "official-access");
        assert_eq!(auth["tokens"]["refresh_token"], "official-refresh");
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("cli_auth_credentials_store = \"file\""));
        let config_doc = config.parse::<DocumentMut>().expect("config toml");
        let relay_provider = config_doc["model_providers"][COMPANION_PROVIDER_ID]
            .as_table()
            .expect("relay provider");
        assert_eq!(relay_provider["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(relay_provider["supports_websockets"].as_bool(), Some(false));
        assert_eq!(
            relay_provider["experimental_bearer_token"].as_str(),
            Some(COMPANION_RELAY_BEARER_TOKEN)
        );
        let desktop = config_doc["desktop"].as_table().expect("desktop table");
        assert_eq!(desktop["theme"].as_str(), Some("dark"));
        assert_eq!(
            desktop["show-ultra-in-model-picker-slider"].as_bool(),
            Some(true)
        );
        let efforts = desktop["enabled-reasoning-efforts"]
            .as_array()
            .expect("reasoning efforts");
        assert_eq!(
            efforts
                .iter()
                .filter_map(|effort| effort.as_str())
                .collect::<Vec<_>>(),
            vec!["high", "ultra"]
        );
        assert!(
            relay_preserved_official_auth_is_ready(temp.path()).expect("preserved relay readiness")
        );

        let repeated = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("repeat relay install");
        assert!(repeated.official_auth.ready);
        assert!(!repeated.official_auth.changed);

        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall relay");
        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("restored auth"),
            original_auth
        );
        let restored_config = fs::read_to_string(temp.path().join("config.toml"))
            .expect("restored config")
            .parse::<DocumentMut>()
            .expect("restored config toml");
        assert_eq!(
            restored_config
                .get("cli_auth_credentials_store")
                .and_then(Item::as_str),
            Some("keyring")
        );
    }

    #[test]
    fn relay_install_does_not_bind_existing_native_auth_to_selected_provider() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "chatgpt",
                "OPENAI_API_KEY": null,
                "tokens": {
                    "access_token": "native-access",
                    "refresh_token": "native-refresh"
                }
            })
            .to_string(),
        )
        .expect("native auth");
        let source_auth_path = temp.path().join("managed-source.json");
        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-one",
                    "refresh_token": "source-refresh-one",
                    "chatgpt_account_id": "workspace-one"
                }
            })
            .to_string(),
        )
        .expect("managed source auth");
        let provider = official_provider(&source_auth_path);

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("install relay");

        assert_eq!(outcome.official_auth.source_provider_id.as_deref(), None);
        let installed_auth =
            read_json_value(&temp.path().join("auth.json")).expect("installed auth");
        assert_eq!(installed_auth["tokens"]["access_token"], "native-access");
        assert_eq!(
            read_companion_state(temp.path())
                .and_then(|marker| marker.official_auth_provider_id)
                .as_deref(),
            None
        );

        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-two",
                    "refresh_token": "source-refresh-two",
                    "chatgpt_account_id": "workspace-two"
                }
            })
            .to_string(),
        )
        .expect("refreshed source auth");

        assert!(
            !sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("sync native auth")
        );
        let mirrored_auth = read_json_value(&temp.path().join("auth.json")).expect("mirrored auth");
        assert_eq!(mirrored_auth["tokens"]["access_token"], "native-access");
        assert_eq!(mirrored_auth["tokens"]["refresh_token"], "native-refresh");
    }

    #[test]
    fn managed_auth_ownership_ignores_only_cli_login_bookkeeping() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        let managed = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": "managed-access",
                "refresh_token": "managed-refresh",
                "id_token": "managed-id",
                "account_id": "managed-account"
            },
            "last_refresh": "2026-12-11T00:00:00Z"
        });
        write_optional_json(&auth_path, Some(&managed)).expect("managed auth");
        let expected_hash = hash_file(&auth_path).expect("hash");
        let snapshot_path = temp.path().join("managed-auth.json");
        fs::copy(&auth_path, &snapshot_path).expect("snapshot");
        let mut current = managed.clone();
        current["tokens"]["login_owner_id"] = serde_json::json!("codex-managed-login");
        current["tokens"]["oauth_provenance"] = serde_json::json!({"source": "codex"});
        write_optional_json(&auth_path, Some(&current)).expect("CLI metadata");
        let backup = ManagedConfigBackup {
            auth_write_hash: Some(expected_hash.clone()),
            auth_write_snapshot: Some("managed-auth.json".to_string()),
            ..ManagedConfigBackup::default()
        };
        assert!(managed_auth_write_matches(&backup, temp.path()).expect("ownership"));
        assert!(!managed_auth_matches(temp.path(), &expected_hash, None).expect("no snapshot"));

        for pointer in [
            "/tokens/access_token",
            "/tokens/refresh_token",
            "/tokens/id_token",
            "/tokens/account_id",
            "/auth_mode",
            "/OPENAI_API_KEY",
            "/last_refresh",
        ] {
            let mut changed = current.clone();
            *changed.pointer_mut(pointer).expect("existing field") = serde_json::json!("external");
            write_optional_json(&auth_path, Some(&changed)).expect("external change");
            assert!(
                !managed_auth_write_matches(&backup, temp.path()).expect("changed ownership"),
                "must not ignore {pointer}"
            );
        }
        for (pointer, key) in [("/tokens", "unknown_metadata"), ("", "login_owner_id")] {
            let mut changed = current.clone();
            changed.pointer_mut(pointer).expect("object")[key] = serde_json::json!("external");
            write_optional_json(&auth_path, Some(&changed)).expect("external metadata");
            assert!(!managed_auth_write_matches(&backup, temp.path()).expect("unknown metadata"));
        }
        write_optional_json(&auth_path, Some(&current)).expect("CLI metadata");
        write_optional_json(&snapshot_path, Some(&current)).expect("tampered snapshot");
        assert!(!managed_auth_write_matches(&backup, temp.path()).expect("snapshot integrity"));
    }

    #[test]
    fn managed_auth_restore_after_cli_bookkeeping_restores_original_login() {
        for previous_auth_exists in [false, true] {
            let temp = tempfile::tempdir().expect("tempdir");
            let auth_path = temp.path().join("auth.json");
            let original = serde_json::json!({"OPENAI_API_KEY": "original-api-key"});
            let mut managed = serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {"access_token": "managed-access", "account_id": "managed-account"}
            });
            write_optional_json(&auth_path, Some(&managed)).expect("managed auth");
            let expected_hash = hash_file(&auth_path).expect("hash");
            fs::copy(&auth_path, temp.path().join("managed-auth.json")).expect("snapshot");
            write_optional_json(&temp.path().join("original-auth.json"), Some(&original))
                .expect("original auth");
            managed["tokens"]["login_owner_id"] = serde_json::json!("codex-managed-login");
            managed["tokens"]["oauth_provenance"] = serde_json::json!("codex");
            write_optional_json(&auth_path, Some(&managed)).expect("CLI metadata");

            restore_managed_auth(
                temp.path(),
                previous_auth_exists,
                Some("original-auth.json"),
                &expected_hash,
                Some("managed-auth.json"),
            )
            .expect("restore managed auth");

            if previous_auth_exists {
                assert_eq!(
                    read_json_value(&auth_path).expect("restored auth"),
                    original
                );
            } else {
                assert!(
                    !auth_path.exists(),
                    "must not leave a bookkeeping-only login"
                );
            }
        }
    }

    #[test]
    fn managed_relay_oauth_mirror_tracks_refreshes_without_overwriting_user_auth() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source_auth_path = temp.path().join("official-source.json");
        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-one",
                    "refresh_token": "source-refresh-one",
                    "chatgpt_account_id": "workspace-one",
                    "last_refresh": "2026-08-01T00:00:00Z"
                }
            })
            .to_string(),
        )
        .expect("source auth");
        let provider = official_provider(&source_auth_path);

        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("install relay");
        assert_eq!(
            read_companion_state(temp.path())
                .and_then(|marker| marker.official_auth_provider_id)
                .as_deref(),
            Some("official-account")
        );

        let mut cli_auth = read_json_value(&temp.path().join("auth.json")).expect("managed auth");
        cli_auth["tokens"]["login_owner_id"] = serde_json::json!("codex-managed-login");
        cli_auth["tokens"]["oauth_provenance"] = serde_json::json!({"source": "codex"});
        write_optional_json(&temp.path().join("auth.json"), Some(&cli_auth)).expect("CLI metadata");

        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-two",
                    "refresh_token": "source-refresh-two",
                    "chatgpt_account_id": "workspace-two",
                    "last_refresh": "2026-08-02T00:00:00Z"
                }
            })
            .to_string(),
        )
        .expect("refreshed source auth");

        assert!(
            sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("sync native auth")
        );
        let mirrored = read_json_value(&temp.path().join("auth.json")).expect("mirrored auth");
        assert_eq!(mirrored["tokens"]["access_token"], "source-access-two");
        assert_eq!(mirrored["tokens"]["chatgpt_account_id"], "workspace-two");

        let user_auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": "user-access",
                "refresh_token": "user-refresh"
            }
        });
        write_optional_json(&temp.path().join("auth.json"), Some(&user_auth)).expect("user login");
        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-three",
                    "refresh_token": "source-refresh-three"
                }
            })
            .to_string(),
        )
        .expect("next source refresh");

        assert!(
            !sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("user auth must win")
        );
        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("user auth remains"),
            user_auth
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_relay_oauth_mirror_rejects_escaped_snapshot_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("codex tempdir");
        let source_auth_path = temp.path().join("official-source.json");
        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-one",
                    "refresh_token": "source-refresh-one"
                }
            })
            .to_string(),
        )
        .expect("source auth");
        let provider = official_provider(&source_auth_path);

        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("install relay");
        let marker = read_companion_state(temp.path()).expect("managed state");
        let managed_snapshot = marker
            .auth_write_snapshot
            .as_deref()
            .map(|path| resolve_codex_relative(temp.path(), path))
            .expect("managed auth snapshot");
        let parent = temp.path().parent().expect("codex temp parent");
        let outside = tempfile::tempdir_in(parent).expect("outside tempdir");
        let outside_snapshot = outside.path().join("managed-auth.json");
        fs::copy(&managed_snapshot, &outside_snapshot).expect("copy managed snapshot");

        let linked_snapshot = temp.path().join("snapshot-link.json");
        symlink(&outside_snapshot, &linked_snapshot).expect("snapshot symlink");
        let mut marker = read_companion_state(temp.path()).expect("managed state");
        marker.auth_write_snapshot = Some("snapshot-link.json".to_string());
        write_companion_state(temp.path(), &marker).expect("write marker");

        fs::write(
            &source_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "source-access-two",
                    "refresh_token": "source-refresh-two"
                }
            })
            .to_string(),
        )
        .expect("refreshed source auth");
        assert!(
            !sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("symlink target outside Codex must be rejected")
        );
        assert_eq!(
            read_json_value(&outside_snapshot).expect("outside snapshot"),
            read_json_value(&managed_snapshot).expect("managed snapshot unchanged")
        );

        let sibling_name = outside
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("sibling directory name");
        let mut marker = read_companion_state(temp.path()).expect("managed state");
        marker.auth_write_snapshot = Some(format!("../{sibling_name}/managed-auth.json"));
        write_companion_state(temp.path(), &marker).expect("write traversal marker");
        assert!(
            !sync_managed_official_oauth_auth(Some(temp.path().to_path_buf()), &provider)
                .expect("traversal target outside Codex must be rejected")
        );
    }

    #[test]
    fn relay_auth_restore_keeps_existing_pure_chatgpt_login() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": "current-access",
                "refresh_token": "current-refresh"
            },
            "last_refresh": "2026-08-06T00:00:00Z"
        });
        fs::write(
            temp.path().join("auth.json"),
            serde_json::to_vec_pretty(&auth).expect("serialize auth"),
        )
        .expect("auth");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            false,
        )
        .expect("keep current official OAuth");
        let status = outcome.official_auth;

        assert!(status.ready);
        assert!(!status.changed);
        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("live auth"),
            auth
        );
    }

    #[test]
    fn relay_install_does_not_reclassify_existing_pat_as_oauth() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth = serde_json::json!({
            "auth_mode": "chatgpt",
            COMPANION_OFFICIAL_AUTH_MODE_FIELD: "pat",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": "at-personal-token",
                "chatgpt_account_id": "workspace-1"
            }
        });
        fs::write(
            temp.path().join("auth.json"),
            serde_json::to_vec_pretty(&auth).expect("serialize auth"),
        )
        .expect("auth");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            false,
        )
        .expect("install relay");

        assert_eq!(outcome.official_auth, CodexOfficialAuthStatus::default());
        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("live auth"),
            auth
        );
    }

    #[test]
    fn normalize_codex_oauth_auth_preserves_expiry_without_overloading_expired() {
        let normalized = normalize_codex_oauth_auth(&serde_json::json!({
            "tokens": {
                "access_token": "opaque-access",
                "refresh_token": "refresh-token",
                "expires_at": 1_900_000_000,
                "expired": false
            }
        }))
        .expect("OAuth auth");

        assert_eq!(normalized["expires_at"], 1_900_000_000);
        assert_eq!(normalized["tokens"]["expires_at"], 1_900_000_000);
        assert_eq!(normalized["expired"], false);
        assert_eq!(normalized["tokens"]["expired"], false);
    }

    #[test]
    fn normalize_codex_pat_drops_mixed_oauth_lifecycle_state() {
        let normalized = normalize_codex_auth(
            &serde_json::json!({
                "auth_mode": "pat",
                "personal_access_token": "at-personal-token",
                "refresh_token": "stale-refresh-token",
                "id_token": "stale-id-token",
                "session_token": "stale-session-token",
                "expires_at": 1_900_000_000,
                "expired": true,
                "last_refresh": "2026-08-01T00:00:00Z"
            }),
            OfficialAuthMode::Pat,
        )
        .expect("PAT auth");

        assert_eq!(normalized["tokens"]["access_token"], "at-personal-token");
        for field in [
            "refresh_token",
            "id_token",
            "session_token",
            "expires_at",
            "expired",
            "last_refresh",
        ] {
            assert!(
                normalized.get(field).is_none() && normalized["tokens"].get(field).is_none(),
                "PAT normalization should remove {field}: {normalized}"
            );
        }
    }

    #[test]
    fn relay_auth_restore_reports_unavailable_without_a_deterministic_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-third-party"}"#,
        )
        .expect("api key auth");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            false,
        )
        .expect("inspect auth");
        let status = outcome.official_auth;

        assert_eq!(status, CodexOfficialAuthStatus::default());
        let auth = read_json_value(&temp.path().join("auth.json")).expect("live auth");
        assert_eq!(auth["auth_mode"], "apikey");
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(!config.contains("show-ultra-in-model-picker-slider"));
        assert!(!config.contains("requires_openai_auth"));
        assert!(!config.contains(COMPANION_RELAY_BEARER_TOKEN));
        assert!(!relay_preserved_official_auth_is_ready(temp.path())
            .expect("unavailable relay readiness"));
    }

    #[test]
    fn preserved_relay_does_not_require_or_replace_official_auth() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_config = "model_provider = \"openai\"\n";
        let original_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-third-party"}"#;
        fs::write(temp.path().join("config.toml"), original_config).expect("config");
        fs::write(temp.path().join("auth.json"), original_auth).expect("auth");

        let outcome = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &["gpt-5.6-sol".to_string()],
            None,
            true,
        )
        .expect("config-only relay install");

        assert!(!outcome.official_auth.ready);
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("restored auth"),
            original_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("relay config");
        assert!(config.contains("model_provider = \"codex-companion\""));
        assert!(config.contains("name = \"OpenAI\""));
        assert!(config.contains("requires_openai_auth = true"));
        assert!(config.contains("supports_websockets = false"));
        assert!(config.contains(COMPANION_RELAY_BEARER_TOKEN));
        let marker = read_companion_state(temp.path()).expect("managed state");
        assert!(marker.auth_write_hash.is_none());
        assert!(marker.auth_write_snapshot.is_none());
        assert!(marker.official_auth_provider_id.is_none());
    }

    #[test]
    fn config_only_relay_install_keeps_native_auth_byte_for_byte() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = concat!(
            "{\n",
            "  \"auth_mode\": \"chatgpt\",\n",
            "  \"OPENAI_API_KEY\": null,\n",
            "  \"tokens\": {\n",
            "    \"access_token\": \"native-access\",\n",
            "    \"refresh_token\": \"native-refresh\"\n",
            "  }\n",
            "}\n"
        );
        fs::write(temp.path().join("auth.json"), original_auth).expect("native auth");
        let before = fs::read(temp.path().join("auth.json")).expect("read auth");

        install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            None,
            true,
        )
        .expect("config-only relay");

        assert_eq!(
            fs::read(temp.path().join("auth.json")).expect("read auth"),
            before
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("relay config");
        assert!(config.contains("model_provider = \"codex-companion\""));
        assert!(config.contains("experimental_bearer_token = \"CODEX_COMPANION_RELAY\""));
    }

    #[test]
    fn relay_install_restores_previous_direct_auth_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "refresh_token": "refresh-token",
                "chatgpt_account_id": "account-id"
            }
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        assert!(fs::read_to_string(temp.path().join("auth.json"))
            .expect("auth")
            .contains("\"OPENAI_API_KEY\": \"sk-test\""));

        let status =
            install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
                .expect("install relay");

        assert!(status.message.contains("auth.json 未被本地代理写入"));
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            original_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(!config.contains("auth_write_hash ="));
    }

    #[test]
    fn relay_install_preserves_refreshed_oauth_and_restores_chatgpt_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {"refresh_token": "original-refresh", "account_id": "account-id"}
            })
            .to_string(),
        )
        .expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": "sk-test",
                "tokens": {
                    "refresh_token": "refreshed-by-codex",
                    "account_id": "account-id",
                    "access_token": "new-access-token"
                }
            })
            .to_string(),
        )
        .expect("refreshed auth");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("auth drift should be merged automatically");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth["OPENAI_API_KEY"], Value::Null);
        assert_eq!(auth["auth_mode"], CODEX_CHATGPT_AUTH_MODE);
        assert_eq!(auth["tokens"]["refresh_token"], "refreshed-by-codex");
        assert_eq!(auth["tokens"]["access_token"], "new-access-token");
    }

    #[test]
    fn relay_install_preserves_user_replaced_api_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-companion"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": "sk-user-current"
            })
            .to_string(),
        )
        .expect("user auth");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("user API key should win without blocking");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth["OPENAI_API_KEY"], "sk-user-current");
        assert_eq!(auth["auth_mode"], "apikey");
    }

    #[test]
    fn uninstall_preserves_auth_refresh_after_direct_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {"refresh_token": "original-refresh"}
            })
            .to_string(),
        )
        .expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": "sk-test",
                "tokens": {"refresh_token": "refreshed-by-codex"}
            })
            .to_string(),
        )
        .expect("refreshed auth");

        uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("auth drift should be merged during uninstall");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth["OPENAI_API_KEY"], Value::Null);
        assert!(auth.get("auth_mode").is_none());
        assert_eq!(auth["tokens"]["refresh_token"], "refreshed-by-codex");
    }

    #[test]
    fn direct_switch_then_uninstall_preserves_intermediate_auth_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "OPENAI_API_KEY": null,
                "tokens": {"refresh_token": "original-refresh"}
            })
            .to_string(),
        )
        .expect("auth");
        let first_auth_path = temp.path().join("first-auth.json");
        fs::write(&first_auth_path, r#"{"api_key":"sk-first"}"#).expect("first auth");
        let first = api_key_provider(Some(format!("file:{}", first_auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &first).expect("first direct");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "apikey",
                "OPENAI_API_KEY": "sk-first",
                "tokens": {"refresh_token": "refreshed-between-switches"}
            })
            .to_string(),
        )
        .expect("refreshed auth");
        let second_auth_path = temp.path().join("second-auth.json");
        fs::write(&second_auth_path, r#"{"api_key":"sk-second"}"#).expect("second auth");
        let second = api_key_provider(Some(format!("file:{}", second_auth_path.display())), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &second).expect("second direct");
        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth["OPENAI_API_KEY"], Value::Null);
        assert_eq!(
            auth["tokens"]["refresh_token"],
            "refreshed-between-switches"
        );
    }

    #[test]
    fn relay_install_keeps_current_auth_for_legacy_marker_without_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        migrate_external_state_to_legacy_marker(temp.path(), |marker| {
            marker.auth_write_snapshot = None;
        });
        let current_auth = serde_json::json!({
            "auth_mode": "oauth",
            "tokens": {"refresh_token": "user-refresh", "account_id": "user-account"}
        });
        fs::write(temp.path().join("auth.json"), current_auth.to_string()).expect("user auth");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("legacy auth drift should preserve current auth");

        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("auth"),
            current_auth
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(!config.contains("codex_companion"), "{config}");
        assert!(
            config.contains("[model_providers.codex-companion]"),
            "{config}"
        );
        assert!(companion_state_path(temp.path()).is_file());
    }

    #[test]
    fn relay_install_respects_auth_deleted_after_direct_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        fs::remove_file(temp.path().join("auth.json")).expect("delete managed auth");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("deleted auth should not block relay install");

        assert!(!temp.path().join("auth.json").exists());
    }

    #[test]
    fn direct_after_relay_restore_backs_up_current_auth_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "old-refresh"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        let first_auth_path = temp.path().join("first-provider-auth.json");
        fs::write(&first_auth_path, r#"{"api_key":"sk-first"}"#).expect("provider auth");
        let first_provider =
            api_key_provider(Some(format!("file:{}", first_auth_path.display())), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &first_provider)
            .expect("install direct");
        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect("install relay");

        let current_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "new-refresh"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &current_auth).expect("auth");
        let second_auth_path = temp.path().join("second-provider-auth.json");
        fs::write(&second_auth_path, r#"{"api_key":"sk-second"}"#).expect("provider auth");
        let second_provider =
            api_key_provider(Some(format!("file:{}", second_auth_path.display())), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &second_provider)
            .expect("install direct again");
        uninstall_companion_provider(Some(temp.path().to_path_buf())).expect("uninstall");

        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            current_auth
        );
    }

    #[test]
    fn uninstall_recovers_when_config_backup_is_missing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "refresh-token"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("config");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        let config_backup = read_companion_state(temp.path())
            .and_then(|marker| marker.config_backup)
            .expect("config backup");
        fs::remove_file(temp.path().join(config_backup)).expect("remove backup");

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("missing config backup should use conservative merge");

        assert!(!status.installed);
        assert_eq!(
            read_json_value(&temp.path().join("auth.json")).expect("auth"),
            serde_json::from_str::<Value>(&original_auth).expect("original auth")
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openai\""));
        assert!(!config.contains("codex_companion"));
    }

    #[test]
    fn uninstall_preserves_current_auth_when_auth_backup_is_unavailable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "refresh-token"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .expect("config");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        let managed_auth = fs::read_to_string(temp.path().join("auth.json")).expect("auth");
        let auth_backup = read_companion_state(temp.path())
            .and_then(|marker| marker.auth_backup)
            .expect("auth backup");
        let auth_backup_path = temp.path().join(auth_backup);
        fs::remove_file(&auth_backup_path).expect("remove auth backup file");
        fs::create_dir_all(&auth_backup_path).expect("replace auth backup with directory");

        let status = uninstall_companion_provider(Some(temp.path().to_path_buf()))
            .expect("missing auth backup should preserve current auth");

        assert!(!status.installed);
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openai\""));
        assert!(!config.contains("codex_companion"));
        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            managed_auth
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_install_rolls_back_auth_when_config_write_fails() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("config.toml");
        fs::write(&config_path, "model_provider = \"openai\"\n").expect("config");
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o444))
            .expect("readonly config");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "refresh-token"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect_err("readonly config should fail");

        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            original_auth
        );
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o644))
            .expect("restore config permissions");
    }

    #[cfg(unix)]
    #[test]
    fn relay_install_rolls_back_auth_restore_when_config_write_fails() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let original_auth = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {"refresh_token": "refresh-token"}
        })
        .to_string();
        fs::write(temp.path().join("auth.json"), &original_auth).expect("auth");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");
        let managed_auth = fs::read_to_string(temp.path().join("auth.json")).expect("auth");
        assert!(managed_auth.contains("\"OPENAI_API_KEY\": \"sk-test\""));
        let config_path = temp.path().join("config.toml");
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o444))
            .expect("readonly config");

        install_companion_provider(Some(temp.path().to_path_buf()), &RelayConfig::default())
            .expect_err("readonly config should fail");

        assert_eq!(
            fs::read_to_string(temp.path().join("auth.json")).expect("auth"),
            managed_auth
        );
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o644))
            .expect("restore config permissions");
    }

    #[test]
    fn direct_env_install_restores_previous_direct_auth_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
        let file_provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);
        install_direct_provider(Some(temp.path().to_path_buf()), &file_provider)
            .expect("install direct file");
        assert!(temp.path().join("auth.json").exists());

        let env_provider = api_key_provider(
            Some("env:OPENROUTER_API_KEY".to_string()),
            Some("env:OPENROUTER_API_KEY".to_string()),
        );
        let status = install_direct_provider(Some(temp.path().to_path_buf()), &env_provider)
            .expect("install direct env");

        assert!(status
            .message
            .contains("prior Companion auth.json write was restored"));
        assert!(!temp.path().join("auth.json").exists());
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("env_key = \"OPENROUTER_API_KEY\""));
        assert!(!config.contains("auth_write_hash ="));
    }

    #[test]
    fn direct_api_key_warns_for_supported_oauth_auth_shapes() {
        for auth in [
            serde_json::json!({"refresh_token": "top-level-refresh"}),
            serde_json::json!({"credentials": {"refresh_token": "credential-refresh"}}),
            serde_json::json!({
                "accounts": [{
                    "platform": "openai",
                    "type": "oauth",
                    "tokens": {"refresh_token": "account-refresh"}
                }]
            }),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            fs::write(temp.path().join("auth.json"), auth.to_string()).expect("auth");
            let auth_path = temp.path().join("provider-auth.json");
            fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("provider auth");
            let provider = api_key_provider(Some(format!("file:{}", auth_path.display())), None);

            let status = install_direct_provider(Some(temp.path().to_path_buf()), &provider)
                .expect("install direct");

            assert!(
                status.message.contains("warning: direct API key mode"),
                "missing warning for auth shape: {}",
                auth
            );
        }
    }

    #[test]
    fn dry_run_does_not_write_history() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n",
        )
        .expect("write");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: true,
            target_provider_id: Some(COMPANION_PROVIDER_ID.to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.plan.source_provider_ids, vec!["openai".to_string()]);
        assert_eq!(outcome.plan.history_files, 1);
        assert_eq!(outcome.plan.history_lines, 1);
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains("\"openai\""));
        assert!(!repair_backup_parent(temp.path()).exists());
    }

    #[test]
    fn repair_transaction_rolls_back_files_after_later_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        let original = "{\"type\":\"session_meta\",\"payload\":{\"model_provider\":\"openai\"}}\n";
        fs::write(&file, original).expect("write original");

        let error = run_repair_transaction(temp.path(), |backup_root| -> Result<()> {
            let root = ensure_repair_backup_root(backup_root, temp.path())?;
            backup_file(&file, root, temp.path())?;
            fs::write(
                &file,
                "{\"type\":\"session_meta\",\"payload\":{\"model_provider\":\"codex-companion\"}}\n",
            )
            .map_err(|source| CompanionError::io(&file, source))?;
            Err(CompanionError::InvalidConfig(
                "simulated later repair failure".to_string(),
            ))
        })
        .expect_err("repair should fail");

        assert!(error.to_string().contains("已从"));
        assert_eq!(fs::read_to_string(&file).expect("restored file"), original);
        let backups = fs::read_dir(repair_backup_parent(temp.path()))
            .expect("repair backups")
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn repair_backup_cleanup_keeps_newest_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let parent = repair_backup_parent(temp.path());
        fs::create_dir_all(&parent).expect("repair parent");
        for name in ["001", "002", "003", "004", "005"] {
            fs::create_dir(parent.join(name)).expect("backup dir");
        }

        cleanup_old_repair_backups(temp.path(), 3).expect("cleanup");

        let mut names = fs::read_dir(&parent)
            .expect("repair backups")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, vec!["003", "004", "005"]);
    }

    #[test]
    fn repair_backup_cleanup_enforces_size_budget_but_keeps_latest_recovery_point() {
        let temp = tempfile::tempdir().expect("tempdir");
        let parent = repair_backup_parent(temp.path());
        for name in ["001", "002", "003"] {
            let dir = parent.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("state_5.sqlite"), [0; 8]).unwrap();
        }
        // Size, not count, forces two snapshots out.
        cleanup_repair_backups_with_limit(temp.path(), 3, 10).unwrap();
        assert!(!parent.join("001").exists());
        assert!(!parent.join("002").exists());
        assert!(parent.join("003").exists());
        cleanup_repair_backups_with_limit(temp.path(), 2, 1).unwrap();
        assert!(parent.join("003").exists());
    }

    #[test]
    fn cleanup_includes_legacy_history_but_preserves_config_and_unknown_backups() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("backups/codex-companion");
        let legacy = parent.join("20260608-150454");
        fs::create_dir_all(legacy.join("sessions")).unwrap();
        fs::create_dir_all(legacy.join("backup-older-history")).unwrap();
        let config = parent.join("20260608-154918");
        fs::create_dir_all(config.join("sessions")).unwrap();
        fs::write(config.join("auth.json"), "do not remove").unwrap();
        let unknown = parent.join("20260608-171753");
        fs::create_dir_all(unknown.join("sessions")).unwrap();
        fs::write(unknown.join("unknown.txt"), "do not remove").unwrap();
        let latest = repair_backup_parent(temp.path()).join("20260922-103922-475");
        fs::create_dir_all(&latest).unwrap();
        cleanup_repair_backups_with_limit(temp.path(), 1, 1).unwrap();
        assert!(!legacy.exists());
        assert!(config.join("auth.json").exists());
        assert!(unknown.join("unknown.txt").exists());
        assert!(latest.exists());
    }

    #[test]
    fn cleanup_preserves_a_backup_referenced_by_active_install() {
        let temp = tempfile::tempdir().unwrap();
        let protected = temp.path().join("backups/codex-companion/20260608-150454");
        fs::create_dir_all(protected.join("sessions")).unwrap();
        let latest = repair_backup_parent(temp.path()).join("20260922-103922-475");
        fs::create_dir_all(&latest).unwrap();
        write_companion_state(
            temp.path(),
            &CompanionConfigMarker {
                backup_root: Some("backups/codex-companion/20260608-150454".into()),
                ..Default::default()
            },
        )
        .unwrap();
        cleanup_repair_backups_with_limit(temp.path(), 1, 1).unwrap();
        assert!(protected.exists());
        assert!(latest.exists());
    }

    #[test]
    fn repair_ignores_its_own_backups() {
        let temp = tempfile::tempdir().expect("tempdir");
        let backup_sessions = temp
            .path()
            .join("backups")
            .join("codex-companion")
            .join("old")
            .join("sessions");
        fs::create_dir_all(&backup_sessions).expect("backup sessions");
        let backup_file = backup_sessions.join("session.jsonl");
        fs::write(
            &backup_file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n",
        )
        .expect("write");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some(COMPANION_PROVIDER_ID.to_string()),
        })
        .expect("repair");

        assert!(outcome.backup_root.is_none());
        assert!(outcome.skipped_reason.is_some());
        assert_eq!(outcome.plan.history_files, 0);
        assert_eq!(outcome.plan.history_lines, 0);
        let text = fs::read_to_string(&backup_file).expect("read");
        assert!(text.contains("\"openai\""));
    }

    #[test]
    fn repair_rewrites_history_and_merges_sqlite_index() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\",\"cwd\":\"/work/project\"}}\n",
        )
        .expect("write");

        let db = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db).expect("db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL);
             INSERT INTO threads (id, model_provider, cwd, rollout_path) VALUES ('s1', 'openai', '', '');",
        )
        .expect("schema");
        drop(conn);

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some(COMPANION_PROVIDER_ID.to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.plan.history_lines, 1);
        assert_eq!(outcome.plan.state_rows, 1);
        assert_eq!(outcome.migrated_history_lines, 1);
        assert_eq!(outcome.migrated_state_rows, 1);
        assert!(outcome.backup_root.is_some());
        assert!(outcome.skipped_reason.is_none());
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains("\"codex-companion\""));
        let conn = Connection::open(&db).expect("db");
        let (provider, cwd): (String, String) = conn
            .query_row(
                "SELECT model_provider, cwd FROM threads WHERE id = 's1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("provider");
        assert_eq!(provider, COMPANION_PROVIDER_ID);
        assert_eq!(cwd, "/work/project");
    }

    #[test]
    fn repair_merges_missing_project_for_target_provider() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"codex-companion\",\"cwd\":\"/work/project\"}}\n",
        )
        .expect("write");

        let db = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db).expect("db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL);
             INSERT INTO threads (id, model_provider, cwd, rollout_path) VALUES ('s1', 'codex-companion', '', '');",
        )
        .expect("schema");
        drop(conn);

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some(COMPANION_PROVIDER_ID.to_string()),
        })
        .expect("repair");

        assert!(outcome.backup_root.is_some());
        assert_eq!(outcome.plan.state_rows, 1);
        assert_eq!(outcome.migrated_history_lines, 0);
        assert_eq!(outcome.migrated_state_rows, 1);
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains("\"codex-companion\""));
        let conn = Connection::open(&db).expect("db");
        let cwd: String = conn
            .query_row("SELECT cwd FROM threads WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("cwd");
        assert_eq!(cwd, "/work/project");
    }

    #[test]
    fn repair_rewrites_sqlite_provider_when_session_file_is_already_repaired() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        fs::write(
            sessions.join("session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"codex-companion\",\"cwd\":\"/work/project\"}}\n",
        )
        .expect("write");

        let db = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db).expect("db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL);
             INSERT INTO threads (id, model_provider, cwd, rollout_path) VALUES ('s1', 'openai', '/work/project', '');",
        )
        .expect("schema");
        drop(conn);

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some(COMPANION_PROVIDER_ID.to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.plan.history_lines, 0);
        assert_eq!(outcome.plan.state_rows, 1);
        assert_eq!(outcome.migrated_history_lines, 0);
        assert_eq!(outcome.migrated_state_rows, 1);
        let provider: String = Connection::open(&db)
            .expect("db")
            .query_row(
                "SELECT model_provider FROM threads WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("provider");
        assert_eq!(provider, COMPANION_PROVIDER_ID);
    }

    #[test]
    fn repair_rewrites_history_for_custom_target() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n",
        )
        .expect("write");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some("openrouter".to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.plan.target_provider_id, "openrouter");
        assert_eq!(outcome.migrated_history_lines, 1);
        assert!(outcome.backup_root.is_some());
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains("\"openrouter\""));
    }

    #[test]
    fn repair_defaults_to_current_codex_model_provider_and_rewrites_history() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openrouter\"\n",
        )
        .expect("config");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        let file = sessions.join("session.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n",
        )
        .expect("write");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: None,
        })
        .expect("repair");

        assert_eq!(outcome.plan.target_provider_id, "openrouter");
        assert_eq!(outcome.migrated_history_lines, 1);
        assert!(outcome.backup_root.is_some());
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains("\"openrouter\""));
    }

    #[test]
    fn repair_defaults_official_auth_without_model_provider_to_openai() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("config.toml"), "").expect("config");
        fs::write(
            temp.path().join("auth.json"),
            r#"{"OPENAI_API_KEY":null,"tokens":{"access_token":"access-token"}}"#,
        )
        .expect("auth");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        fs::write(
            sessions.join("session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"cc-switch-bucket\",\"cwd\":\"/work/project\"}}\n",
        )
        .expect("write");
        let db = temp.path().join(CODEX_STATE_DB_FILENAME);
        let conn = Connection::open(&db).expect("db");
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL);
             INSERT INTO threads (id, model_provider, cwd, rollout_path) VALUES ('s1', 'cc-switch-bucket', '', '');",
        )
        .expect("schema");
        drop(conn);

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: None,
        })
        .expect("repair");

        assert_eq!(outcome.plan.target_provider_id, "openai");
        assert_eq!(
            outcome.plan.source_provider_ids,
            vec!["cc-switch-bucket".to_string()]
        );
        assert_eq!(outcome.migrated_state_rows, 1);
        assert_eq!(outcome.migrated_history_lines, 1);
        let text = fs::read_to_string(sessions.join("session.jsonl")).expect("session");
        assert!(text.contains("\"openai\""));
        let conn = Connection::open(&db).expect("db");
        let provider: String = conn
            .query_row(
                "SELECT model_provider FROM threads WHERE id = 's1'",
                [],
                |row| row.get(0),
            )
            .expect("provider");
        assert_eq!(provider, "openai");
    }

    #[test]
    fn repair_history_scan_ignores_non_session_jsonl_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        let random = temp.path().join("logs");
        fs::create_dir_all(&sessions).expect("sessions");
        fs::create_dir_all(&random).expect("logs");
        fs::write(
            sessions.join("session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"old-bucket\"}}\n",
        )
        .expect("session");
        fs::write(
            random.join("not-a-session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s2\",\"model_provider\":\"backup-bucket\"}}\n",
        )
        .expect("random");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: true,
            plugins: false,
            dry_run: true,
            target_provider_id: Some("openai".to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.plan.history_files, 1);
        assert_eq!(
            outcome.plan.source_provider_ids,
            vec!["old-bucket".to_string()]
        );
    }

    #[test]
    fn plugin_only_repair_collects_provider_ids_from_plugins() {
        let temp = tempfile::tempdir().expect("tempdir");
        let plugin_dir = temp.path().join("plugin-state");
        fs::create_dir_all(&plugin_dir).expect("plugin dir");
        let file = plugin_dir.join("plugin.json");
        fs::write(
            &file,
            r#"{"provider":"openai","nested":{"modelProvider":"custom"}}"#,
        )
        .expect("write");

        let outcome = repair_state(RepairOptions {
            codex_dir: temp.path().to_path_buf(),
            history: false,
            plugins: true,
            dry_run: false,
            target_provider_id: Some("codex-companion".to_string()),
        })
        .expect("repair");

        assert_eq!(outcome.migrated_plugin_files, 1);
        assert_eq!(
            outcome.plan.source_provider_ids,
            vec!["custom".to_string(), "openai".to_string()]
        );
        let text = fs::read_to_string(&file).expect("read");
        assert!(text.contains(r#""provider": "codex-companion""#));
        assert!(text.contains(r#""modelProvider": "codex-companion""#));
    }

    #[test]
    fn azure_direct_is_rejected_before_any_profile_changes() {
        let temp = tempfile::tempdir().unwrap();
        let codex = temp.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(
            codex.join("config.toml"),
            "# user config\nmodel = 'gpt-6.2-sol'\n",
        )
        .unwrap();
        let original = fs::read(codex.join("config.toml")).unwrap();
        let provider: ProviderConfig = serde_json::from_value(serde_json::json!({
            "id":"azure", "name":"Azure", "kind":"openai_compatible", "baseUrl":"https://fixture.openai.azure.com/openai/v1",
            "authRef":"file:/does-not-exist", "modelMap":{"gpt-6.2-sol":"custom-deployment"}, "account":{"authMode":"azure_api_key"}, "enabled":true,"priority":1
        })).unwrap();
        let error = install_direct_provider(Some(codex.clone()), &provider).unwrap_err();
        assert!(error.to_string().contains("Azure 部署映射"));
        assert_eq!(fs::read(codex.join("config.toml")).unwrap(), original);
        assert!(!codex.join("auth.json").exists());
    }

    #[test]
    fn install_direct_provider_writes_native_codex_provider() {
        let temp = tempfile::tempdir().expect("tempdir");
        let provider = ProviderConfig {
            id: "openrouter".to_string(),
            name: "OpenRouter".to_string(),
            kind: codex_companion_core::ProviderKind::OpenAiCompatible,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            websocket_url: None,
            auth_ref: Some("env:OPENROUTER_API_KEY".to_string()),
            direct_auth_ref: Some("env:OPENROUTER_API_KEY".to_string()),
            model_map: Default::default(),
            priority: 100,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        };

        let status = install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");

        assert!(status.installed);
        assert_eq!(status.model_provider.as_deref(), Some("openrouter"));
        let text = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(text.contains("model_provider = \"openrouter\""));
        assert!(text.contains("[model_providers.openrouter]"), "{text}");
        assert!(text.contains("base_url = \"https://openrouter.ai/api/v1\""));
        assert!(text.contains("env_key = \"OPENROUTER_API_KEY\""));
        assert!(text.contains("requires_openai_auth = true"));
        assert!(!text.contains("api_key_env_var"));
        assert!(!text.contains("codex_companion"));
    }

    #[test]
    fn direct_install_migrates_root_inline_providers_to_explicit_subtables() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openrouter\"\nmodel_providers = { keep-me = { name = \"Keep me\", base_url = \"https://keep.example/v1\" }, openrouter = { name = \"Old name\", custom_option = \"keep\" } }\n",
        )
        .expect("config");
        let provider = api_key_provider(Some("env:OPENROUTER_API_KEY".to_string()), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");

        let text = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(text.contains("[model_providers.openrouter]"), "{text}");
        assert!(!text.contains("openrouter = {"), "{text}");
        assert!(text.contains("custom_option = \"keep\""), "{text}");
        assert!(text.contains("[model_providers.keep-me]"), "{text}");
        assert!(text.contains("name = \"Keep me\""), "{text}");
        assert!(!text.contains("codex_companion"), "{text}");
        assert!(companion_state_path(temp.path()).is_file());
    }

    #[test]
    fn switching_direct_provider_preserves_unmanaged_openai_table() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"openai\"\n\n[model_providers.openai]\nname = \"User OpenAI\"\nbase_url = \"https://example.test/v1\"\n",
        )
        .expect("config");
        let mut first = api_key_provider(Some("env:FIRST_API_KEY".to_string()), None);
        first.id = "first-provider".to_string();
        first.name = "First".to_string();
        let second = api_key_provider(Some("env:SECOND_API_KEY".to_string()), None);

        install_direct_provider(Some(temp.path().to_path_buf()), &first).expect("first direct");
        install_direct_provider(Some(temp.path().to_path_buf()), &second).expect("second direct");

        let text = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(text.contains("[model_providers.openai]"), "{text}");
        assert!(text.contains("name = \"User OpenAI\""), "{text}");
        assert!(!text.contains("[model_providers.first-provider]"), "{text}");
        assert!(text.contains("[model_providers.openrouter]"), "{text}");
    }

    #[test]
    fn install_direct_provider_with_file_key_writes_codex_auth_json() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("provider-auth.json");
        fs::write(&auth_path, r#"{"api_key":"sk-test"}"#).expect("auth");
        let provider = ProviderConfig {
            id: "openrouter".to_string(),
            name: "OpenRouter".to_string(),
            kind: codex_companion_core::ProviderKind::OpenAiCompatible,
            base_url: "https://openrouter.ai/api/v1".to_string(),
            websocket_url: None,
            auth_ref: Some(format!("file:{}", auth_path.display())),
            direct_auth_ref: None,
            model_map: Default::default(),
            priority: 100,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        };

        let status = install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");

        assert!(status.installed);
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openrouter\""));
        assert!(config.contains("requires_openai_auth = true"));
        assert!(!config.contains("env_key ="));
        assert!(!config.contains("api_key_env_var"));
        let auth = fs::read_to_string(temp.path().join("auth.json")).expect("codex auth");
        assert!(auth.contains("\"OPENAI_API_KEY\": \"sk-test\""));
    }

    #[test]
    fn relay_install_writes_official_oauth_tokens() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("config.toml"),
            r#"
model_provider = "old-direct"

[model_providers.old-direct]
name = "Old Direct"
base_url = "https://old.example/v1"

[model_providers.keep-me]
name = "Keep Me"
base_url = "https://keep.example/v1"
"#,
        )
        .expect("config");
        let auth_path = temp.path().join("official-auth.json");
        fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "access-token",
                    "id_token": "id-token",
                    "refresh_token": "refresh-token",
                    "chatgpt_account_id": "account-id",
                    "email": "mark@example.com",
                    "plan_type": "team"
                }
            })
            .to_string(),
        )
        .expect("auth");
        let provider = ProviderConfig {
            id: "official-mark".to_string(),
            name: "mark@example.com".to_string(),
            kind: codex_companion_core::ProviderKind::OfficialCodex,
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            websocket_url: None,
            auth_ref: Some(format!("file:{}", auth_path.display())),
            direct_auth_ref: None,
            model_map: Default::default(),
            priority: 50,
            enabled: true,
            refresh_interval_seconds: codex_companion_core::default_refresh_interval_seconds(),
            account: None,
        };

        let status = install_companion_provider_for_relay(
            Some(temp.path().to_path_buf()),
            &RelayConfig::default(),
            None,
            &[],
            Some(&provider),
            false,
        )
        .expect("install relay")
        .codex;

        assert!(status.installed);
        assert_eq!(
            status.model_provider.as_deref(),
            Some(COMPANION_PROVIDER_ID)
        );
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"codex-companion\""));
        assert!(config.contains("[model_providers.old-direct]"));
        assert!(config.contains("[model_providers.codex-companion]"));
        assert!(config.contains("[model_providers.keep-me]"));
        assert!(!config.contains("openai_base_url"));
        let auth = fs::read_to_string(temp.path().join("auth.json")).expect("codex auth");
        assert!(auth.contains("\"OPENAI_API_KEY\": null"));
        assert!(auth.contains("\"access_token\": \"access-token\""));
        assert!(auth.contains("\"refresh_token\": \"refresh-token\""));
        assert!(auth.contains("\"chatgpt_account_id\": \"account-id\""));
    }

    #[test]
    fn direct_install_preserves_official_oauth_for_native_codex() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("official-auth.json");
        fs::write(
            &auth_path,
            r#"{"tokens":{"access_token":"access-token","refresh_token":"refresh-token"}}"#,
        )
        .expect("auth");

        install_direct_provider(
            Some(temp.path().to_path_buf()),
            &official_provider(&auth_path),
        )
        .expect("official OAuth native install");
        let config = fs::read_to_string(temp.path().join("config.toml")).expect("config");
        assert!(config.contains("model_provider = \"openai\""));
        let auth = read_json_value(&temp.path().join("auth.json")).expect("auth");
        assert_eq!(auth["tokens"]["access_token"], "access-token");
        assert_eq!(auth["tokens"]["refresh_token"], "refresh-token");
    }

    #[test]
    fn install_direct_official_pat_marks_native_codex_auth_for_reimport() {
        let temp = tempfile::tempdir().expect("tempdir");
        let provider_auth = temp.path().join("provider-pat.json");
        fs::write(
            &provider_auth,
            r#"{"auth_mode":"pat","access_token":"stale-access-token","personal_access_token":"at-personal-token","chatgpt_account_id":"workspace-1"}"#,
        )
        .expect("provider auth");
        let provider = official_provider(&provider_auth);

        install_direct_provider(Some(temp.path().to_path_buf()), &provider)
            .expect("install direct");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("Codex auth");
        assert_eq!(auth["auth_mode"], CODEX_CHATGPT_AUTH_MODE);
        assert_eq!(
            auth[COMPANION_OFFICIAL_AUTH_MODE_FIELD],
            OfficialAuthMode::Pat.as_str()
        );
        assert_eq!(auth["tokens"]["access_token"], "at-personal-token");
        assert_eq!(auth["tokens"]["chatgpt_account_id"], "workspace-1");
    }

    #[test]
    fn direct_official_pat_clears_stale_oauth_refresh_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(
            temp.path().join("auth.json"),
            serde_json::json!({
                "auth_mode": "chatgpt",
                "expires_at": 1_900_000_000,
                "last_refresh": "2026-08-01T00:00:00Z",
                "tokens": {
                    "access_token": "old-oauth-access",
                    "refresh_token": "old-oauth-refresh",
                    "id_token": "old-oauth-id",
                    "expires_at": 1_900_000_000,
                    "expired": false
                }
            })
            .to_string(),
        )
        .expect("existing OAuth auth");
        let provider_auth = temp.path().join("provider-pat.json");
        fs::write(
            &provider_auth,
            r#"{"auth_mode":"pat","personal_access_token":"at-personal-token"}"#,
        )
        .expect("provider PAT");

        install_direct_provider(
            Some(temp.path().to_path_buf()),
            &official_provider(&provider_auth),
        )
        .expect("install direct PAT");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("Codex auth");
        assert_eq!(auth["tokens"]["access_token"], "at-personal-token");
        for field in [
            "refresh_token",
            "id_token",
            "expires_at",
            "expired",
            "last_refresh",
        ] {
            assert!(
                auth.get(field).is_none() && auth["tokens"].get(field).is_none(),
                "stale OAuth field {field} should be removed: {auth}"
            );
        }
    }

    #[test]
    fn install_direct_official_pat_from_env_marks_native_codex_auth() {
        const PAT_ENV: &str = "CODEX_COMPANION_TEST_OFFICIAL_PAT";

        let temp = tempfile::tempdir().expect("tempdir");
        let mut provider = official_provider(&temp.path().join("unused.json"));
        provider.auth_ref = Some(format!("env:{PAT_ENV}"));
        provider.account = Some(ProviderAccountInfo {
            auth_mode: Some("pat".to_string()),
            account_id: Some("workspace-from-env".to_string()),
            ..ProviderAccountInfo::default()
        });
        std::env::set_var(PAT_ENV, "at-personal-token");
        let result = install_direct_provider(Some(temp.path().to_path_buf()), &provider);
        std::env::remove_var(PAT_ENV);
        result.expect("install direct PAT from env");

        let auth = read_json_value(&temp.path().join("auth.json")).expect("Codex auth");
        assert_eq!(
            auth[COMPANION_OFFICIAL_AUTH_MODE_FIELD],
            OfficialAuthMode::Pat.as_str()
        );
        assert_eq!(auth["tokens"]["access_token"], "at-personal-token");
        assert_eq!(auth["tokens"]["chatgpt_account_id"], "workspace-from-env");
    }
}
