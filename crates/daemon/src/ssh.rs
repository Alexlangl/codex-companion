use crate::CompanionDaemon;
use codex_companion_core::{
    atomic_write_private_file,
    runtime_preferences::{self, SshTarget},
    CompanionError, ProviderKind, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, process::Command, time::Duration};
const REMOTE_SCRIPT: &str = include_str!("ssh_remote.py");
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshSyncPreview {
    pub id: String,
    pub target_id: String,
    pub provider_id: String,
    pub files: Vec<String>,
    pub history_preserved: bool,
    pub expires_at: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshSyncHistory {
    pub target_id: String,
    pub operation_id: String,
    pub provider_id: String,
    pub destination: String,
    pub codex_dir: String,
    pub created_at: String,
    pub status: String,
}
#[derive(Serialize, Deserialize)]
struct Journal {
    summary: SshSyncHistory,
    target: SshTarget,
}
fn journal_path(daemon: &CompanionDaemon, id: &str) -> Result<PathBuf> {
    preview_path(daemon, id)?;
    Ok(daemon
        .store
        .data_dir()
        .join("ssh-sync-history")
        .join(format!("{id}.json")))
}
fn write_journal(daemon: &CompanionDaemon, journal: &Journal) -> Result<()> {
    let path = journal_path(daemon, &journal.summary.operation_id)?;
    atomic_write_private_file(
        &path,
        &serde_json::to_vec(journal).map_err(|e| CompanionError::json(&path, e))?,
    )
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedPreview {
    target: SshTarget,
    provider_id: String,
    credential_hash: String,
    expires_at: i64,
    payload: Value,
}
fn invalid(message: impl Into<String>) -> CompanionError {
    CompanionError::InvalidConfig(message.into())
}
fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}
fn preview_path(daemon: &CompanionDaemon, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(invalid("同步 ID 无效"));
    }
    Ok(daemon
        .store
        .data_dir()
        .join("ssh-previews")
        .join(format!("{id}.json")))
}
fn target(daemon: &CompanionDaemon, id: &str) -> Result<SshTarget> {
    runtime_preferences::read(&daemon.store)?
        .ssh_targets
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| invalid("SSH 主机不存在"))
}
fn ssh_command(target: &SshTarget) -> Command {
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-p",
        &target.port.to_string(),
    ]);
    if let Some(path) = &target.identity_file {
        command.arg("-i").arg(path);
    }
    if let Some(path) = &target.known_hosts_file {
        command
            .arg("-o")
            .arg(format!("UserKnownHostsFile={}", path.display()));
    }
    let remote_command=format!("for companion_python in python3 python3.13 python3.12 python3.11; do if \"$companion_python\" -c 'import tomllib' >/dev/null 2>&1; then exec \"$companion_python\" -c {}; fi; done; exit 127",quote(REMOTE_SCRIPT));
    command
        .arg("--")
        .arg(&target.destination)
        .arg(remote_command);
    command
}
fn remote(target: &SshTarget, payload: Value) -> Result<Value> {
    let output = crate::process_io::run(
        &mut ssh_command(target),
        serde_json::to_vec(&payload).map_err(|e| invalid(e.to_string()))?,
        Duration::from_secs(20),
    )?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = if stderr.contains("Host key verification failed")
            || stderr.contains("REMOTE HOST IDENTIFICATION")
        {
            "SSH 主机身份未验证或已变化，请先检查 known_hosts"
        } else if stderr.contains("Permission denied") {
            "SSH 身份认证失败"
        } else if stderr.contains("another account") {
            "远端历史属于其他账号，请使用独立 Codex 目录"
        } else if stderr.contains("newer") {
            "远端凭据更新，已拒绝用旧凭据覆盖"
        } else if stderr.contains("changed") {
            "预览后配置或历史已变化，请重新预览"
        } else {
            "SSH 操作失败；需要可信主机密钥、Python 3.11+ 和可写的 Codex 目录"
        };
        return Err(invalid(message));
    }
    serde_json::from_slice(&output.stdout).map_err(|_| invalid("SSH 返回格式无效"))
}
impl CompanionDaemon {
    pub fn check_ssh_target(&self, target_id: &str) -> Result<Value> {
        let target = target(self, target_id)?;
        remote(
            &target,
            json!({"operation":"check","root":target.codex_dir}),
        )
    }
    pub fn preview_ssh_sync(&self, target_id: &str, provider_id: &str) -> Result<SshSyncPreview> {
        let target = target(self, target_id)?;
        let provider = self
            .store
            .load()?
            .providers
            .get(provider_id)
            .cloned()
            .ok_or_else(|| invalid("账号不存在"))?;
        if !crate::launch::provider_can_direct_connect(&provider) {
            return Err(invalid("此账号需要本机协议转换，不能直接同步至远端"));
        }
        let auth = codex_companion_state::remote_auth_payload(&provider)?;
        let auth = serde_json::to_string(&auth).map_err(|e| invalid(e.to_string()))?;
        let snapshot = remote(
            &target,
            json!({"operation":"preview","root":target.codex_dir}),
        )?;
        let mut config = snapshot
            .get("config")
            .and_then(Value::as_str)
            .unwrap_or("")
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| invalid("远端 Codex 配置无法解析"))?;
        let namespace = if provider.kind == ProviderKind::OfficialCodex {
            "openai"
        } else {
            provider_id
        };
        config["model_provider"] = toml_edit::value(namespace);
        if namespace != "openai" {
            config["model_providers"][namespace]["name"] = toml_edit::value(&provider.name);
            config["model_providers"][namespace]["base_url"] = toml_edit::value(&provider.base_url);
            config["model_providers"][namespace]["wire_api"] = toml_edit::value("responses");
            config["model_providers"][namespace]["requires_openai_auth"] = toml_edit::value(true);
            // Credentials live in auth.json; no local env variable or old token may shadow them.
            if let Some(table) = config["model_providers"][namespace].as_table_like_mut() {
                for key in ["env_key", "api_key_env_var", "experimental_bearer_token"] {
                    table.remove(key);
                }
            }
        }
        let id = hash(&format!(
            "{}:{}:{}",
            target.id,
            provider_id,
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let expires = chrono::Utc::now() + chrono::Duration::minutes(5);
        let payload = json!({"operation":"apply","operationId":id,"root":target.codex_dir,"config":config.to_string(),"auth":auth,"providerNamespace":namespace,"configHash":snapshot["configHash"],"authHash":snapshot["authHash"]});
        let saved = SavedPreview {
            target: target.clone(),
            provider_id: provider_id.into(),
            credential_hash: hash(&auth),
            expires_at: expires.timestamp(),
            payload,
        };
        let path = preview_path(self, &id)?;
        atomic_write_private_file(
            &path,
            &serde_json::to_vec(&saved).map_err(|e| invalid(e.to_string()))?,
        )?;
        Ok(SshSyncPreview {
            id,
            target_id: target.id,
            provider_id: provider_id.into(),
            files: vec!["config.toml".into(), "auth.json".into()],
            history_preserved: true,
            expires_at: expires.to_rfc3339(),
        })
    }
    pub fn apply_ssh_sync(&self, preview_id: &str) -> Result<Value> {
        let path = preview_path(self, preview_id)?;
        let saved: SavedPreview =
            serde_json::from_slice(&fs::read(&path).map_err(|e| CompanionError::io(&path, e))?)
                .map_err(|e| CompanionError::json(&path, e))?;
        if saved.expires_at < chrono::Utc::now().timestamp() {
            let _ = fs::remove_file(&path);
            return Err(invalid("同步预览已过期，请重新预览"));
        }
        let current_target = target(self, &saved.target.id)?;
        if serde_json::to_value(&current_target).ok() != serde_json::to_value(&saved.target).ok() {
            return Err(invalid("SSH 设置已变化，请重新预览"));
        }
        let provider = self
            .store
            .load()?
            .providers
            .get(&saved.provider_id)
            .cloned()
            .ok_or_else(|| invalid("账号已删除"))?;
        let auth = serde_json::to_string(&codex_companion_state::remote_auth_payload(&provider)?)
            .map_err(|e| invalid(e.to_string()))?;
        if hash(&auth) != saved.credential_hash {
            return Err(invalid("账号凭据已更新，请重新预览"));
        }
        let mut journal = Journal {
            target: current_target.clone(),
            summary: SshSyncHistory {
                target_id: current_target.id.clone(),
                operation_id: preview_id.into(),
                provider_id: saved.provider_id,
                destination: current_target.destination.clone(),
                codex_dir: current_target.codex_dir.clone(),
                created_at: chrono::Utc::now().to_rfc3339(),
                status: "pending".into(),
            },
        };
        // Persist before sending: if the channel drops after a remote commit,
        // the user can still restore this exact target from the history view.
        write_journal(self, &journal)?;
        let result = remote(&current_target, saved.payload)?;
        journal.summary.status = "applied".into();
        let _ = write_journal(self, &journal);
        let _ = fs::remove_file(&path);
        Ok(result)
    }
    pub fn ssh_sync_history(&self) -> Result<Vec<SshSyncHistory>> {
        let directory = self.store.data_dir().join("ssh-sync-history");
        if !directory.exists() {
            return Ok(vec![]);
        }
        let mut history = Vec::new();
        for entry in fs::read_dir(&directory)
            .map_err(|e| CompanionError::io(&directory, e))?
            .flatten()
        {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if let Ok(bytes) = fs::read(entry.path()) {
                if let Ok(journal) = serde_json::from_slice::<Journal>(&bytes) {
                    history.push(journal.summary);
                }
            }
        }
        history.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        history.truncate(100);
        Ok(history)
    }
    pub fn rollback_ssh_sync(&self, target_id: &str, operation_id: &str) -> Result<Value> {
        preview_path(self, operation_id)?;
        let path = journal_path(self, operation_id)?;
        let mut journal: Journal =
            serde_json::from_slice(&fs::read(&path).map_err(|e| CompanionError::io(&path, e))?)
                .map_err(|e| CompanionError::json(&path, e))?;
        if journal.target.id != target_id {
            return Err(invalid("同步记录不属于所选主机"));
        }
        let result = remote(
            &journal.target,
            json!({"operation":"rollback","operationId":operation_id,"root":journal.target.codex_dir}),
        )?;
        journal.summary.status = "restored".into();
        write_journal(self, &journal)?;
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_protocol_failure_cases_are_transactional() {
        let python = ["python3.13", "python3.12", "python3.11", "python3"]
            .into_iter()
            .find(|python| {
                Command::new(python)
                    .args(["-c", "import tomllib"])
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .expect("SSH integration tests require Python 3.11+");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = Command::new(python)
            .arg(root.join("tests/ssh_remote_test.py"))
            .arg(root.join("src/ssh_remote.py"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn ssh_always_checks_host_identity_and_never_puts_credentials_on_argv() {
        let target = SshTarget {
            id: "t".into(),
            name: "t".into(),
            destination: "test@example.com".into(),
            port: 2222,
            codex_dir: "/home/test/.codex".into(),
            identity_file: None,
            known_hosts_file: None,
        };
        let command = ssh_command(&target);
        let args: Vec<_> = command.get_args().map(|v| v.to_string_lossy()).collect();
        assert!(args.contains(&"StrictHostKeyChecking=yes".into()));
        assert!(args.contains(&"BatchMode=yes".into()));
        assert!(args.contains(&"ControlPath=none".into()));
        assert_eq!(args[args.len() - 2], "test@example.com");
    }
    #[test]
    fn mock_remote_preview_apply_rollback_preserves_history_and_permissions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("codex");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("config.toml"),
            "model_provider='old'\nmodel='gpt-6.2-sol'\n",
        )
        .unwrap();
        let auth = r#"{"tokens":{"account_id":"same","access_token":"fixture"}}"#;
        fs::write(root.join("auth.json"), auth).unwrap();
        let call = |payload: Value| {
            let python = ["python3.13", "python3.12", "python3.11", "python3"]
                .into_iter()
                .find(|python| {
                    Command::new(python)
                        .args(["-c", "import tomllib"])
                        .output()
                        .is_ok_and(|o| o.status.success())
                })
                .expect("SSH integration tests require Python 3.11+");
            let mut command = Command::new(python);
            command.args(["-c", REMOTE_SCRIPT]);
            let output = crate::process_io::run(
                &mut command,
                serde_json::to_vec(&payload).unwrap(),
                Duration::from_secs(3),
            )
            .unwrap();
            assert!(
                output.success,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        let snapshot = call(json!({"operation":"preview","root":root}));
        let result = call(
            json!({"operation":"apply","root":root,"operationId":"abc123","auth":auth,"config":"model_provider='openai'\nmodel='gpt-6.2-sol'\n","providerNamespace":"openai","authHash":snapshot["authHash"],"configHash":snapshot["configHash"]}),
        );
        assert_eq!(result["applied"], true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        call(json!({"operation":"rollback","root":root,"operationId":"abc123"}));
        assert!(fs::read_to_string(root.join("config.toml"))
            .unwrap()
            .contains("'old'"));
    }
}
