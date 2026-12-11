//! Optional runtime preferences live separately from provider credentials/config.
use crate::{atomic_write_private_file, CompanionError, ConfigStore, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Mutex};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum AccountProxy {
    #[default]
    Inherit,
    Direct,
    Url {
        url: String,
        #[serde(default)]
        bypass: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RuntimePreferences {
    pub revision: u64,
    pub global_proxy: AccountProxy,
    pub codex_dir: Option<PathBuf>,
    pub account_proxies: BTreeMap<String, AccountProxy>,
    pub ssh_targets: Vec<SshTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTarget {
    pub id: String,
    pub name: String,
    /// OpenSSH host alias or user@host. Never interpreted by a local shell.
    pub destination: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub codex_dir: String,
    #[serde(default)]
    pub identity_file: Option<PathBuf>,
    /// Existing trusted known_hosts file; unknown/changed keys are refused.
    #[serde(default)]
    pub known_hosts_file: Option<PathBuf>,
}
fn default_port() -> u16 {
    22
}
static WRITE_LOCK: Mutex<()> = Mutex::new(());
fn path(store: &ConfigStore) -> PathBuf {
    store.data_dir().join("runtime-preferences.json")
}

pub fn read(store: &ConfigStore) -> Result<RuntimePreferences> {
    let path = path(store);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| CompanionError::json(&path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RuntimePreferences::default()),
        Err(e) => Err(CompanionError::io(path, e)),
    }
}

pub fn save(store: &ConfigStore, preferences: &RuntimePreferences) -> Result<()> {
    validate(preferences)?;
    let _guard = WRITE_LOCK
        .lock()
        .map_err(|_| invalid("runtime preferences lock poisoned"))?;
    fs::create_dir_all(store.data_dir()).map_err(|e| CompanionError::io(store.data_dir(), e))?;
    let lock_path = store.data_dir().join("runtime-preferences.lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| CompanionError::io(&lock_path, e))?;
    lock.lock().map_err(|e| CompanionError::io(&lock_path, e))?;
    let current = read(store)?;
    if current.revision != preferences.revision {
        return Err(invalid("运行设置已在其他窗口更新，请重新加载"));
    }
    let mut preferences = preferences.clone();
    preferences.revision = current
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("设置版本溢出"))?;
    let path = path(store);
    let bytes =
        serde_json::to_vec_pretty(&preferences).map_err(|e| CompanionError::json(&path, e))?;
    atomic_write_private_file(&path, &bytes)
}

pub fn validate(preferences: &RuntimePreferences) -> Result<()> {
    if let Some(path) = &preferences.codex_dir {
        if !path.is_absolute()
            || path.parent().is_none()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(invalid("Codex 目录必须是绝对路径，不能是文件系统根目录"));
        }
        if path.exists() && !path.is_dir() {
            return Err(invalid("Codex 目录指向一个文件"));
        }
    }
    for (id, proxy) in std::iter::once(("global", &preferences.global_proxy)).chain(
        preferences
            .account_proxies
            .iter()
            .map(|(id, p)| (id.as_str(), p)),
    ) {
        if id.trim().is_empty() {
            return Err(invalid("账号 ID 不能为空"));
        }
        if let AccountProxy::Url { url, bypass } = proxy {
            let parsed = url::Url::parse(url).map_err(|_| invalid("代理 URL 无效"))?;
            if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h")
                || parsed.host_str().is_none()
                || parsed.fragment().is_some()
                || parsed.query().is_some()
                || !matches!(parsed.path(), "" | "/")
            {
                return Err(invalid(
                    "代理只支持 HTTP/HTTPS/SOCKS5 地址，不支持路径或查询参数",
                ));
            }
            if bypass.iter().any(|v| v.contains(['\n', '\r', '\0'])) {
                return Err(invalid("代理绕过规则包含无效字符"));
            }
        }
    }
    let mut ids = std::collections::BTreeSet::new();
    for target in &preferences.ssh_targets {
        if target.id.trim().is_empty() || !ids.insert(&target.id) {
            return Err(invalid("SSH ID 为空或重复"));
        }
        if target.destination.is_empty()
            || target.destination.starts_with('-')
            || target
                .destination
                .chars()
                .any(|c| !(c.is_ascii_alphanumeric() || "@._-:[]".contains(c)))
        {
            return Err(invalid("SSH 主机格式无效"));
        }
        if target.port == 0
            || !target.codex_dir.starts_with('/')
            || target.codex_dir.contains(['\0', '\n', '\r'])
            || target.codex_dir.split('/').any(|p| p == "..")
        {
            return Err(invalid("SSH Codex 目录必须为绝对路径，端口必须有效"));
        }
    }
    Ok(())
}
fn invalid(message: &str) -> CompanionError {
    CompanionError::InvalidConfig(message.into())
}

pub fn account_proxy(store: &ConfigStore, provider_id: &str) -> Result<AccountProxy> {
    let mut preferences = read(store)?;
    Ok(
        match preferences
            .account_proxies
            .remove(provider_id)
            .unwrap_or_default()
        {
            AccountProxy::Inherit => preferences.global_proxy,
            explicit => explicit,
        },
    )
}

/// Share this builder for all requests to a provider, including WS handshakes.
pub fn provider_http_client_builder(
    store: &ConfigStore,
    provider_id: &str,
) -> Result<reqwest::ClientBuilder> {
    crate::http_client::provider_builder(&account_proxy(store, provider_id)?)
}

/// Resolve WS with exactly the same explicit/bypass/system policy as HTTP.
pub fn provider_proxy_url(
    store: &ConfigStore,
    provider_id: &str,
    destination: &str,
) -> Result<Option<String>> {
    let url = url::Url::parse(destination).map_err(|_| invalid("请求 URL 无效"))?;
    crate::http_client::provider_proxy(&account_proxy(store, provider_id)?, &url)
}

/// No global environment is mutated. Direct uses empty values to override
/// inherited/login-shell proxy variables; returning to Inherit needs no rollback.
pub fn provider_desktop_environment(
    store: &ConfigStore,
    provider_id: &str,
) -> Result<Vec<(String, String)>> {
    crate::http_client::provider_environment(&account_proxy(store, provider_id)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn global_proxy_applies_to_inherit_but_never_overrides_explicit_account_choice() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("config.json"));
        let mut settings = RuntimePreferences::default();
        settings.global_proxy = AccountProxy::Url {
            url: "http://localhost:7890".into(),
            bypass: vec![],
        };
        settings
            .account_proxies
            .insert("direct".into(), AccountProxy::Direct);
        save(&store, &settings).unwrap();
        assert_eq!(
            account_proxy(&store, "default").unwrap(),
            settings.global_proxy
        );
        assert_eq!(
            account_proxy(&store, "direct").unwrap(),
            AccountProxy::Direct
        );
        assert!(
            save(&store, &settings).is_err(),
            "stale revision must not overwrite a newer save"
        );
    }

    #[test]
    fn old_config_defaults_and_proxy_settings_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("config.json"));
        assert!(read(&store).unwrap().account_proxies.is_empty());
        let mut settings = RuntimePreferences::default();
        settings
            .account_proxies
            .insert("a".into(), AccountProxy::Direct);
        save(&store, &settings).unwrap();
        assert_eq!(account_proxy(&store, "a").unwrap(), AccountProxy::Direct);
        assert_eq!(
            provider_proxy_url(&store, "a", "wss://example.com").unwrap(),
            None
        );
    }
    #[test]
    fn explicit_proxy_protects_loopback_and_obeys_bypass_for_http_and_ws() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("config.json"));
        let mut settings = RuntimePreferences::default();
        settings.account_proxies.insert(
            "a".into(),
            AccountProxy::Url {
                url: "socks5h://localhost:9999".into(),
                bypass: vec![".internal.test".into()],
            },
        );
        save(&store, &settings).unwrap();
        for url in [
            "https://127.0.0.2:456",
            "wss://[::1]/",
            "https://x.internal.test",
        ] {
            assert_eq!(provider_proxy_url(&store, "a", url).unwrap(), None);
        }
        assert_eq!(
            provider_proxy_url(&store, "a", "wss://example.com")
                .unwrap()
                .as_deref(),
            Some("socks5h://localhost:9999")
        );
    }
    #[test]
    fn rejects_ssh_option_injection_and_invalid_proxy_schemes() {
        let mut settings = RuntimePreferences::default();
        settings.account_proxies.insert(
            "x".into(),
            AccountProxy::Url {
                url: "file:///tmp/x".into(),
                bypass: vec![],
            },
        );
        assert!(validate(&settings).is_err());
        settings.account_proxies.clear();
        settings.ssh_targets.push(SshTarget {
            id: "a".into(),
            name: "A".into(),
            destination: "-oProxyCommand=evil".into(),
            port: 22,
            codex_dir: "/tmp/codex".into(),
            identity_file: None,
            known_hosts_file: None,
        });
        assert!(validate(&settings).is_err());
    }
}
