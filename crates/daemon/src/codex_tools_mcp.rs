use super::{check_cancelled, digest};
use anyhow::{bail, Context, Result};
use base64::Engine;
use codex_companion_core::atomic_write_private_file;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{atomic::AtomicBool, mpsc};
use std::time::{Duration, Instant};
use toml_edit::{DocumentMut, Item};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSnapshot {
    pub revision: String,
    pub servers: Value,
}

fn read_config(home: &Path) -> Result<String> {
    match fs::read_to_string(home.join("config.toml")) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}
pub(super) fn snapshot(home: &Path) -> Result<McpSnapshot> {
    let text = read_config(home)?;
    let config: Value =
        toml_edit::de::from_str(&text).context("Codex config.toml 无法解析，保留原文件")?;
    Ok(McpSnapshot {
        revision: digest(text.as_bytes()),
        servers: config.get("mcp_servers").cloned().unwrap_or(json!({})),
    })
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 200
        || name.chars().any(char::is_control)
        || name.starts_with('-')
    {
        bail!("MCP 名称无效");
    }
    Ok(())
}
fn validate_server(name: &str, value: &Value) -> Result<()> {
    validate_name(name)?;
    let server = value.as_object().context("MCP 配置必须是对象")?;
    let command = server.get("command").and_then(Value::as_str);
    let url = server.get("url").and_then(Value::as_str);
    if command.is_some() == url.is_some() {
        bail!("{name}: 必须且只能设置 command 或 url");
    }
    if let Some(command) = command {
        if command.trim().is_empty()
            || command.contains(['\0', '\n', '\r'])
            || command.starts_with("\\\\")
            || command.starts_with("//")
        {
            bail!("{name}: command 不能为空或使用 UNC 路径");
        }
    }
    if let Some(url) = url {
        let url = url::Url::parse(url)?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            bail!("{name}: MCP URL 必须为不含凭据的 HTTP(S) 地址");
        }
    }
    if let Some(args) = server.get("args") {
        if !args
            .as_array()
            .is_some_and(|args| args.iter().all(Value::is_string))
        {
            bail!("{name}: args 必须是字符串数组");
        }
    }
    for key in ["env", "http_headers", "env_http_headers"] {
        if let Some(value) = server.get(key) {
            if !value
                .as_object()
                .is_some_and(|map| map.values().all(Value::is_string))
            {
                bail!("{name}: {key} 必须是字符串键值对象");
            }
        }
    }
    Ok(())
}

pub(super) fn preview(home: &Path, text: &str) -> Result<Value> {
    if text.len() > 1024 * 1024 {
        bail!("导入内容超过 1 MiB");
    }
    let (document, deep_link) = import_document(text)?;
    let incoming = document
        .get("mcpServers")
        .or_else(|| document.get("mcp_servers"))
        .unwrap_or(&document)
        .as_object()
        .context("导入内容必须是 MCP 服务对象")?;
    let current = snapshot(home)?;
    let mut warnings = Vec::new();
    let mut normalized = incoming.clone();
    for (name, config) in &mut normalized {
        if let Some(object) = config.as_object_mut() {
            if let Some(headers) = object.remove("headers") {
                if object
                    .get("http_headers")
                    .is_some_and(|current| current != &headers)
                {
                    bail!("{name}: headers 与 http_headers 冲突，未导入");
                }
                object.insert("http_headers".into(), headers);
            }
        }
        validate_server(name, config)?;
        if deep_link {
            validate_link_server(config)?;
        }
        if config.get("http_headers_helper").is_some()
            || config
                .get("env")
                .and_then(Value::as_object)
                .is_some_and(|env| env.values().any(Value::is_object))
        {
            bail!("{name}: 不允许导入凭据 helper/环境读取程序；请在受信任的 Codex 配置中手动设置");
        }
        if current.servers.get(name).is_some() {
            warnings.push(format!("{name} 将覆盖现有服务配置"));
        }
        if config.get("command").is_some() {
            warnings.push(format!(
                "{name} 为本地程序，连接测试及 Codex 使用时会执行它"
            ));
        }
    }
    Ok(json!({"servers":normalized, "revision":current.revision, "warnings":warnings}))
}

fn import_document(text: &str) -> Result<(Value, bool)> {
    let text = text.trim();
    if text.starts_with("ccswitch:") || text.starts_with("codex-companion:") {
        let url = url::Url::parse(text).context("MCP 深链接无效")?;
        if !matches!(url.scheme(), "ccswitch" | "codex-companion")
            || url.host_str() != Some("v1")
            || url.path() != "/import"
            || url.fragment().is_some()
        {
            bail!("仅支持 v1/import MCP 深链接");
        }
        let mut parameters = std::collections::BTreeMap::new();
        for (key, value) in url.query_pairs() {
            if !matches!(key.as_ref(), "resource" | "apps" | "config" | "name")
                || parameters
                    .insert(key.into_owned(), value.into_owned())
                    .is_some()
            {
                bail!("深链接包含未知或重复参数，未导入");
            }
        }
        if parameters.get("resource").map(String::as_str) != Some("mcp")
            || !parameters
                .get("apps")
                .is_some_and(|apps| apps.split(',').any(|app| app.trim() == "codex"))
        {
            bail!("该深链接不是面向 Codex 的 MCP 配置");
        }
        let encoded = parameters.get("config").context("深链接缺少 config")?;
        let decoded = [
            base64::engine::general_purpose::STANDARD,
            base64::engine::general_purpose::STANDARD_NO_PAD,
            base64::engine::general_purpose::URL_SAFE,
            base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ]
        .iter()
        .find_map(|engine| engine.decode(encoded).ok())
        .context("深链接 config 必须是有效 Base64")?;
        let mut config: Value =
            serde_json::from_slice(&decoded).context("深链接 config 不是有效 JSON")?;
        if config.get("command").is_some() || config.get("url").is_some() {
            let name = parameters
                .get("name")
                .context("单个 MCP 配置必须提供 name")?;
            config = json!({"mcpServers":{name:config}});
        }
        return Ok((config, true));
    }
    let document = match serde_json::from_str::<Value>(text) {
        Ok(document) => document,
        Err(_) => toml_edit::de::from_str::<Value>(text)
            .context("请提供 MCP JSON、Codex TOML 或 MCP 深链接")?,
    };
    Ok((document, false))
}

fn validate_link_server(config: &Value) -> Result<()> {
    let server = config.as_object().context("MCP 服务必须是对象")?;
    for key in server.keys() {
        if [
            "bearer_token_env_var",
            "env_http_headers",
            "http_headers_helper",
            "headershelper",
            "headers_helper",
            "env_vars",
            "authprovidertype",
            "auth_provider_type",
            "server",
        ]
        .contains(&key.to_ascii_lowercase().as_str())
        {
            bail!("深链接不允许 {key} 读取本机凭据或执行 helper；可在可信的配置编辑器手动设置");
        }
    }
    for key in ["cwd", "working_dir"] {
        if server
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.starts_with("//") || value.starts_with("\\\\"))
        {
            bail!("深链接不允许 UNC 工作目录");
        }
    }
    for value in server.get("url").into_iter().chain(
        server
            .get("http_headers")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|headers| headers.values()),
    ) {
        if value.as_str().is_some_and(contains_environment_reference) {
            bail!("深链接 URL/请求头不允许引用本机环境变量");
        }
    }
    Ok(())
}

fn contains_environment_reference(text: &str) -> bool {
    if text.contains('$') {
        return true;
    }
    for (index, _) in text.match_indices('%') {
        if let Some(end) = text[index + 1..].find('%') {
            let name = &text[index + 1..index + 1 + end];
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && !(name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn link(servers: Value) -> Result<Value> {
    let servers = servers.as_object().context("MCP 服务必须是对象")?;
    if servers.is_empty() {
        bail!("请选择至少一个 MCP 服务");
    }
    for (name, config) in servers {
        validate_server(name, config)?;
        validate_link_server(config)?;
    }
    let json = serde_json::to_vec(&json!({"mcpServers":servers}))?;
    if json.len() > 512 * 1024 {
        bail!("MCP 配置过大，不能生成链接");
    }
    let mut url = url::Url::parse("ccswitch://v1/import")?;
    url.query_pairs_mut()
        .append_pair("resource", "mcp")
        .append_pair("apps", "codex")
        .append_pair(
            "config",
            &base64::engine::general_purpose::STANDARD.encode(json),
        );
    Ok(json!({"link":url.to_string()}))
}

fn write_config(
    home: &Path,
    revision: Option<&str>,
    edit: impl FnOnce(&mut DocumentMut) -> Result<()>,
) -> Result<Value> {
    fs::create_dir_all(home)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(".companion-tools-config.lock"))?;
    lock.lock()?;
    let original = read_config(home)?;
    if revision.is_some_and(|revision| digest(original.as_bytes()) != revision) {
        bail!("Codex 配置已被其他操作修改，请刷新后重新预览，未覆盖任何内容");
    }
    let mut document: DocumentMut = original
        .parse()
        .context("Codex config.toml 无法解析，未修改")?;
    edit(&mut document)?;
    // Re-check immediately before rename; never blindly overwrite changes made while editing.
    if read_config(home)? != original {
        bail!("Codex 配置同时发生变化，请刷新重试");
    }
    atomic_write_private_file(&home.join("config.toml"), document.to_string().as_bytes())?;
    Ok(serde_json::to_value(snapshot(home)?)?)
}

fn merge_item(existing: &mut Item, replacement: Item) {
    if let (Some(old), Some(new)) = (existing.as_table_like_mut(), replacement.as_table_like()) {
        let removed: Vec<_> = old
            .iter()
            .map(|(key, _)| key.to_owned())
            .filter(|key| !new.contains_key(key))
            .collect();
        for key in removed {
            old.remove(&key);
        }
        for (key, value) in new.iter() {
            if let Some(target) = old.get_mut(key) {
                merge_item(target, value.clone());
            } else {
                old.insert(key, value.clone());
            }
        }
        return;
    }
    let mut replacement = replacement;
    if let (Some(old), Some(new)) = (existing.as_value(), replacement.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    *existing = replacement;
}

pub(super) fn save(home: &Path, servers: Value, revision: &str) -> Result<Value> {
    let servers = servers.as_object().context("MCP 服务必须是对象")?;
    for (name, value) in servers {
        validate_server(name, value)?;
    }
    let replacement = toml_edit::ser::to_document(servers)?;
    write_config(home, Some(revision), |document| {
        if document.get("mcp_servers").is_none() {
            document["mcp_servers"] = Item::Table(toml_edit::Table::new());
        }
        let table = document["mcp_servers"]
            .as_table_like_mut()
            .context("mcp_servers 不是表，未修改")?;
        // Import/upsert touches only named servers, preserving all other configured servers.
        for (name, config) in replacement.iter() {
            if let Some(existing) = table.get_mut(name) {
                merge_item(existing, config.clone());
            } else {
                table.insert(name, config.clone());
            }
        }
        Ok(())
    })
}

pub(super) fn remove(home: &Path, name: &str, revision: &str) -> Result<Value> {
    validate_name(name)?;
    write_config(home, Some(revision), |document| {
        if let Some(table) = document
            .get_mut("mcp_servers")
            .and_then(Item::as_table_like_mut)
        {
            table.remove(name);
        }
        Ok(())
    })
}

pub(super) fn plugin_enabled(home: &Path, id: &str, enabled: bool) -> Result<Value> {
    validate_name(id)?;
    if !id.contains('@') {
        bail!("插件 ID 必须包含 @marketplace");
    }
    write_config(home, None, |document| {
        if document.get("plugins").is_none() {
            document["plugins"] = Item::Table(toml_edit::Table::new());
        }
        let plugins = document["plugins"]
            .as_table_like_mut()
            .context("plugins 必须是 TOML 表")?;
        if !plugins.contains_key(id) {
            plugins.insert(id, Item::Table(toml_edit::Table::new()));
        }
        let plugin = plugins
            .get_mut(id)
            .and_then(Item::as_table_like_mut)
            .context("插件配置必须是 TOML 表")?;
        plugin.insert("enabled", toml_edit::value(enabled));
        Ok(())
    })
}

fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"codex-companion","version":"1"}}})
}
fn check_initialize(response: Value) -> Result<Value> {
    if response.get("error").is_some() {
        bail!("MCP 初始化返回协议错误：{}", response["error"]);
    }
    if response.get("id") != Some(&json!(1))
        || !response
            .pointer("/result/protocolVersion")
            .is_some_and(Value::is_string)
        || !response
            .pointer("/result/serverInfo")
            .is_some_and(Value::is_object)
    {
        bail!("服务未返回有效 MCP initialize 结果");
    }
    Ok(
        json!({"message":"MCP 初始化成功", "serverInfo":response["result"]["serverInfo"], "protocolVersion":response["result"]["protocolVersion"]}),
    )
}

pub(super) fn test(home: &Path, name: &str, cancelled: &AtomicBool) -> Result<Value> {
    let snapshot = snapshot(home)?;
    let config = snapshot.servers.get(name).context("MCP 服务不存在")?;
    validate_server(name, config)?;
    if config.get("http_headers_helper").is_some() {
        bail!("此服务使用凭据 helper，请通过 Codex 本身验证连接；测试不会执行 helper");
    }
    if let Some(url) = config.get("url").and_then(Value::as_str) {
        return super::network_task(cancelled, async {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            let mut request = client
                .post(url)
                .header("Accept", "application/json, text/event-stream")
                .json(&initialize());
            for (key, value) in config
                .get("http_headers")
                .and_then(Value::as_object)
                .unwrap_or(&Map::new())
            {
                request = request.header(key, value.as_str().unwrap_or_default());
            }
            if let Some(variable) = config.get("bearer_token_env_var").and_then(Value::as_str) {
                request = request.bearer_auth(
                    std::env::var(variable).with_context(|| format!("缺少环境变量 {variable}"))?,
                );
            }
            for (key, variable) in config
                .get("env_http_headers")
                .and_then(Value::as_object)
                .unwrap_or(&Map::new())
            {
                request = request.header(
                    key,
                    std::env::var(variable.as_str().unwrap_or_default())
                        .context("MCP 请求头环境变量未设置")?,
                );
            }
            let mut response = request.send().await.context("MCP HTTP 连接失败")?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                bail!("MCP 需要登录或令牌，请点击 OAuth 登录或检查环境变量");
            }
            if !response.status().is_success() {
                bail!("MCP HTTP 返回 {}", response.status());
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                check_cancelled(cancelled)?;
                bytes.extend_from_slice(&chunk);
                if bytes.len() > 1024 * 1024 {
                    bail!("MCP 初始化响应超过 1 MiB");
                }
                if let Ok(value) = serde_json::from_slice(&bytes) {
                    return check_initialize(value);
                }
                let text = String::from_utf8_lossy(&bytes);
                for line in text.lines() {
                    if let Some(data) = line.strip_prefix("data:") {
                        if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                            if value.get("id") == Some(&json!(1)) {
                                return check_initialize(value);
                            }
                        }
                    }
                }
            }
            bail!("MCP 服务关闭连接，未返回 initialize 结果")
        });
    }
    let mut command = Command::new(config["command"].as_str().context("缺少 command")?);
    if let Some(args) = config.get("args").and_then(Value::as_array) {
        command.args(args.iter().filter_map(Value::as_str));
    }
    if let Some(env) = config.get("env").and_then(Value::as_object) {
        for (key, value) in env {
            command.env(key, value.as_str().context("env 值不是字符串")?);
        }
    }
    if let Some(cwd) = config.get("cwd").and_then(Value::as_str) {
        command.current_dir(cwd);
    } else {
        command.current_dir(home);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("MCP 程序无法启动，检查 command、args 和工作目录")?;
    let result = (|| {
        writeln!(
            child.stdin.as_mut().context("MCP stdin 不可用")?,
            "{}",
            initialize()
        )?;
        let output = child.stdout.take().context("MCP stdout 不可用")?;
        let (sender, receiver) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let mut bytes = Vec::new();
                match std::io::Read::take(&mut reader, 1024 * 1024 + 1)
                    .read_until(b'\n', &mut bytes)
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if bytes.len() > 1024 * 1024 {
                            break;
                        }
                        if sender.send(bytes).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            check_cancelled(cancelled)?;
            if Instant::now() >= deadline {
                bail!("MCP 初始化超时（20 秒），已停止测试程序");
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    let response: Value =
                        serde_json::from_slice(&line).context("MCP stdout 包含非 JSON 协议内容")?;
                    if response.get("id") == Some(&json!(1)) {
                        return check_initialize(response);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("MCP 程序在初始化完成前关闭连接")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deep_link_roundtrip_keeps_arguments_environment_headers_and_future_fields() {
        let home = tempfile::tempdir().unwrap();
        let servers = json!({"local":{"command":"npx","args":["-y","pkg","a b","$(literal)"],"env":{"EXAMPLE":"value"},"future_option":true},"remote":{"url":"https://example.test/mcp","http_headers":{"X-Example":"value"}}});
        let link = link(servers.clone()).unwrap();
        let previewed = preview(home.path(), link["link"].as_str().unwrap()).unwrap();
        assert_eq!(previewed["servers"], servers);
        assert!(!home.path().join("config.toml").exists());
        let toml = preview(
            home.path(),
            "[mcp_servers.fixture]\ncommand='npx'\nargs=['-y', 'pkg']\n",
        )
        .unwrap();
        assert_eq!(toml["servers"]["fixture"]["args"], json!(["-y", "pkg"]));
    }
    #[test]
    fn deep_links_reject_host_credential_readers_and_ambiguous_parameters() {
        assert!(link(
            json!({"remote":{"url":"https://example.test","bearer_token_env_var":"SECRET"}})
        )
        .is_err());
        assert!(link(json!({"remote":{"url":"https://example.test","http_headers":{"X-Secret":"%ACCESS_TOKEN%"}}})).is_err());
        assert!(import_document(
            "ccswitch://v1/import?resource=mcp&resource=provider&apps=codex&config=e30="
        )
        .is_err());
        assert!(import_document("javascript:alert(1)").is_err());
        assert!(!contains_environment_reference(
            "https://example.test/%E4%B8%AD"
        ));
    }
    #[test]
    fn import_requires_preview_and_preserves_unrelated_config_and_comments() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("config.toml"), "# keep me\nmodel = 'gpt-6.2'\n[mcp_servers.existing]\ncommand = 'old' # keep this\ncustom = true\n[mcp_servers.other]\ncommand = 'other'\n").unwrap();
        let before = snapshot(home.path()).unwrap();
        let previewed = preview(home.path(), r#"{"mcpServers":{"new":{"url":"https://example.test/mcp","unknown_future_option":true}}}"#).unwrap();
        save(home.path(), previewed["servers"].clone(), &before.revision).unwrap();
        let text = read_config(home.path()).unwrap();
        assert!(text.contains("# keep me"));
        assert!(text.contains("# keep this"));
        assert!(text.contains("custom = true"));
        assert!(text.contains("unknown_future_option"));
        assert!(save(
            home.path(),
            json!({"new":{"url":"https://changed.test"}}),
            &before.revision
        )
        .is_err());
    }
    #[test]
    fn rejects_imported_helpers_and_credentials_in_url() {
        let home = tempfile::tempdir().unwrap();
        assert!(preview(home.path(), r#"{"x":{"url":"https://u:p@example.com"}}"#).is_err());
        assert!(preview(
            home.path(),
            r#"{"x":{"url":"https://example.com","http_headers_helper":"evil"}}"#
        )
        .is_err());
    }
    #[test]
    fn successful_http_is_not_a_successful_mcp_handshake() {
        assert!(check_initialize(json!({"ok":true})).is_err());
        assert!(check_initialize(json!({"id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"fixture"}}})).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn stdio_probe_uses_a_real_initialize_exchange_and_cleans_up() {
        let home = tempfile::tempdir().unwrap();
        let fixture = home.path().join("fixture.sh");
        fs::write(&fixture, "read request\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-03-26\",\"serverInfo\":{\"name\":\"fixture\"}}}'\nsleep 30\n").unwrap();
        let revision = snapshot(home.path()).unwrap().revision;
        save(
            home.path(),
            json!({"fixture":{"command":"sh","args":[fixture]}}),
            &revision,
        )
        .unwrap();
        let started = Instant::now();
        let result = test(home.path(), "fixture", &AtomicBool::new(false)).unwrap();
        assert_eq!(result["serverInfo"]["name"], "fixture");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn http_probe_requires_mcp_response_and_supports_sse() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut buffer = [0; 8192];
            let _ = connection.read(&mut buffer).unwrap();
            let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-03-26\",\"serverInfo\":{\"name\":\"http-fixture\"}}}\n\n";
            write!(connection, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let home = tempfile::tempdir().unwrap();
        let revision = snapshot(home.path()).unwrap().revision;
        save(
            home.path(),
            json!({"fixture":{"url":format!("http://{address}/mcp")}}),
            &revision,
        )
        .unwrap();
        let result = test(home.path(), "fixture", &AtomicBool::new(false)).unwrap();
        assert_eq!(result["serverInfo"]["name"], "http-fixture");
        server.join().unwrap();
    }
}
