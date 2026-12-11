use super::{check_cancelled, ToolAction};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliInstallation {
    pub path: PathBuf,
    pub source: String,
    pub version: Option<String>,
    pub can_update: bool,
    pub wsl_distribution: Option<String>,
}

pub(super) fn run(mut command: Command, cancelled: &AtomicBool, seconds: u64) -> Result<String> {
    check_cancelled(cancelled)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("RUST_BACKTRACE", "0");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("无法启动命令；检查 CLI 是否安装以及路径权限")?;
    let stdout = child.stdout.take().context("读取 stdout 失败")?;
    let stderr = child.stderr.take().context("读取 stderr 失败")?;
    let reader = |stream: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let mut stream = stream;
            let mut chunk = [0; 8192];
            let mut oversized = false;
            while let Ok(count) = stream.read(&mut chunk) {
                if count == 0 {
                    break;
                }
                if buffer.len() + count <= 8 * 1024 * 1024 {
                    buffer.extend_from_slice(&chunk[..count]);
                } else {
                    oversized = true;
                }
            }
            (buffer, oversized)
        })
    };
    let out = reader(Box::new(stdout));
    let err = reader(Box::new(stderr));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut stopped = None;
    let status = loop {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) || Instant::now() >= deadline {
            stopped = Some(if Instant::now() >= deadline {
                "命令超时；可以重试，已加载的列表仍保留"
            } else {
                "操作已取消"
            });
            kill_tree(child.id());
            let _ = child.kill();
            break child.wait()?;
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // A completed wrapper can leave grandchildren with inherited pipes. Close the process group.
    kill_tree(child.id());
    let (output, oversized) = out
        .join()
        .map_err(|_| anyhow::anyhow!("读取命令输出失败"))?;
    let (error, _) = err
        .join()
        .map_err(|_| anyhow::anyhow!("读取命令错误失败"))?;
    if let Some(reason) = stopped {
        bail!(reason);
    }
    if !status.success() {
        let error = String::from_utf8_lossy(&error);
        if error.to_ascii_lowercase().contains("login") || error.contains("authenticated") {
            bail!("CLI 要求登录，请先点击登录 Codex，再重试");
        }
        bail!(
            "CLI 失败（{}）：{}",
            status,
            error.chars().take(1500).collect::<String>()
        );
    }
    if oversized {
        bail!("CLI 输出超过 8 MiB，拒绝截断解析；原列表保留");
    }
    Ok(String::from_utf8(output).context("CLI 返回非 UTF-8 输出")?)
}

fn kill_tree(id: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{id}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &id.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub(crate) fn wsl_home(home: &Path) -> Option<(String, String)> {
    let text = home.to_string_lossy().replace('\\', "/");
    let rest = text
        .strip_prefix("//wsl.localhost/")
        .or_else(|| text.strip_prefix("//wsl$/"))?;
    let (distro, path) = rest.split_once('/')?;
    if distro.is_empty() || distro.starts_with('-') {
        return None;
    }
    Some((distro.to_string(), format!("/{path}")))
}

pub fn resolve_cli(home: &Path) -> Result<Option<CliInstallation>> {
    resolve(home, &AtomicBool::new(false))
}

pub(super) fn resolve(home: &Path, cancelled: &AtomicBool) -> Result<Option<CliInstallation>> {
    if let Some((distribution, _)) = wsl_home(home) {
        let mut command = Command::new("wsl.exe");
        command.args([
            "--distribution",
            &distribution,
            "--exec",
            "sh",
            "-c",
            "exec \"${SHELL:-/bin/sh}\" -lic 'command -v codex || true'",
        ]);
        let output = run(command, cancelled, 10)?;
        let Some(path) = output
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| line.starts_with('/'))
        else {
            return Ok(None);
        };
        let mut realpath = Command::new("wsl.exe");
        realpath.args([
            "--distribution",
            &distribution,
            "--exec",
            "readlink",
            "-f",
            "--",
            path,
        ]);
        let can_update = run(realpath, cancelled, 10)
            .ok()
            .is_some_and(|path| path.contains("/node_modules/@openai/codex/"));
        let mut installation = CliInstallation {
            path: path.into(),
            source: "wsl".into(),
            version: None,
            can_update,
            wsl_distribution: Some(distribution),
        };
        installation.version = run(
            codex_command(&installation, home, &["--version"]),
            cancelled,
            10,
        )
        .ok()
        .map(|text| text.trim().to_string());
        return Ok(Some(installation));
    }
    let mut candidates: Vec<(PathBuf, &str)> = std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .flat_map(|dir| {
                    if cfg!(windows) {
                        vec![
                            (dir.join("codex.exe"), "path"),
                            (dir.join("codex.cmd"), "path"),
                        ]
                    } else {
                        vec![(dir.join("codex"), "path")]
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    #[cfg(unix)]
    {
        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut command = Command::new(&shell);
        let interactive = matches!(
            Path::new(&shell).file_name().and_then(|name| name.to_str()),
            Some("bash" | "zsh" | "fish")
        );
        command.args([if interactive { "-lic" } else { "-lc" }, "command -v codex"]);
        if let Ok(output) = run(command, cancelled, 5) {
            if let Some(path) = output
                .lines()
                .rev()
                .map(str::trim)
                .find(|path| path.starts_with('/'))
            {
                candidates.push((PathBuf::from(path), "loginShell"));
            }
        }
    }
    for app in ["ChatGPT", "Codex"] {
        candidates.push((
            PathBuf::from(format!(
                "/Applications/{app}.app/Contents/Resources/codex-cli/bin/codex"
            )),
            "desktop",
        ));
        candidates.push((
            PathBuf::from(format!("/Applications/{app}.app/Contents/Resources/codex")),
            "desktop",
        ));
    }
    for (path, source) in candidates {
        if !path.is_file() {
            continue;
        }
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let normalized = canonical.to_string_lossy().replace('\\', "/");
        let desktop = normalized.contains(".app/Contents/") || normalized.contains("/WindowsApps/");
        let npm = normalized.contains("/node_modules/@openai/codex/")
            || (path.extension().is_some_and(|ext| ext == "cmd")
                && std::fs::read_to_string(&path)
                    .ok()
                    .is_some_and(|text| text.contains("@openai") && text.contains("codex")));
        let source = if desktop {
            "desktop"
        } else if npm {
            "npm"
        } else {
            source
        };
        let mut installation = CliInstallation {
            path,
            source: source.into(),
            version: None,
            can_update: npm && !desktop,
            wsl_distribution: None,
        };
        installation.version = run(
            codex_command(&installation, home, &["--version"]),
            cancelled,
            10,
        )
        .ok()
        .map(|text| text.trim().to_string());
        if installation.version.is_some() {
            return Ok(Some(installation));
        }
    }
    Ok(None)
}

pub(super) fn codex_command(installation: &CliInstallation, home: &Path, args: &[&str]) -> Command {
    let mut command;
    if let Some((distribution, linux_home)) = wsl_home(home) {
        command = Command::new("wsl.exe");
        command
            .args([
                "--distribution",
                &distribution,
                "--exec",
                "env",
                &format!("CODEX_HOME={linux_home}"),
            ])
            .arg(&installation.path);
    } else {
        command = Command::new(&installation.path);
        command.env("CODEX_HOME", home);
    }
    command.args(args);
    // Project plugins/config are deliberately not discovered from the Companion checkout.
    if home.is_dir() {
        command.current_dir(home);
    } else {
        command.current_dir(std::env::temp_dir());
    }
    command
}

fn input(value: &str) -> Result<&str> {
    if value.is_empty() || value.starts_with('-') || value.contains(['\0', '\n', '\r']) {
        bail!("名称或来源为空，或包含不允许的控制字符/选项前缀");
    }
    Ok(value)
}

pub(super) fn strict_json(output: &str, list: Option<&str>) -> Result<Value> {
    let value: Value = serde_json::from_str(output)
        .context("CLI 未返回有效 JSON；原列表保留。请升级兼容的 Codex CLI 后重试")?;
    match list {
        Some("plugins")
            if !value.get("installed").is_some_and(Value::is_array)
                || !value.get("available").is_some_and(Value::is_array) =>
        {
            bail!("插件列表 JSON 结构不兼容；原列表保留")
        }
        Some("marketplaces")
            if !value.is_array() && !value.get("marketplaces").is_some_and(Value::is_array) =>
        {
            bail!("市场列表 JSON 结构不兼容；原列表保留")
        }
        None if !value.is_object() && !value.is_array() => bail!("CLI JSON 结果结构不兼容"),
        _ => Ok(value),
    }
}

pub(super) fn execute(home: &Path, action: &ToolAction, cancelled: &AtomicBool) -> Result<Value> {
    let installation = resolve(home, cancelled)?;
    if matches!(action, ToolAction::CliCheck) {
        let latest = super::network_task(cancelled, async {
            let response = reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()?
                .get("https://registry.npmjs.org/@openai%2Fcodex/latest")
                .send()
                .await?
                .error_for_status()?;
            let body: Value = response.json().await?;
            body.get("version")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("npm 未返回版本")
        })?;
        return Ok(json!({"installation": installation, "latest": latest}));
    }
    if matches!(action, ToolAction::CliInstall | ToolAction::CliUpdate) {
        if let Some(existing) = &installation {
            if !existing.can_update {
                bail!("检测到 {} 安装。桌面内置 CLI 随桌面应用更新；其他安装请使用原安装渠道，不能用 npm 覆盖", existing.source);
            }
        }
        let mut command;
        if let Some((distribution, _)) = wsl_home(home) {
            command = Command::new("wsl.exe");
            command.args([
                "--distribution",
                &distribution,
                "--exec",
                "sh",
                "-c",
                "exec \"${SHELL:-/bin/sh}\" -lic 'npm install --global @openai/codex@latest'",
            ]);
        } else {
            command = Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" });
            command.args(["install", "--global", "@openai/codex@latest"]);
        }
        let output = run(command, cancelled, 300)?;
        return Ok(json!({"message":output, "installation":resolve(home, cancelled)?}));
    }
    let installation = installation.context("未找到 Codex CLI。请先安装，或把现有安装加入 PATH")?;
    let mut args: Vec<&str> = Vec::new();
    let mut list = None;
    let mut json_output = true;
    match action {
        ToolAction::PluginsRefresh => {
            args.extend(["plugin", "list", "--available", "--json"]);
            list = Some("plugins");
        }
        ToolAction::PluginInstall { id } => args.extend(["plugin", "add", "--json", input(id)?]),
        ToolAction::PluginRemove { id } => args.extend(["plugin", "remove", "--json", input(id)?]),
        ToolAction::PluginUpdate { id } => {
            input(id)?;
            let (_, marketplace) = id
                .rsplit_once('@')
                .context("插件 ID 必须包含 @marketplace")?;
            // Remote catalogs are refreshed by `plugin add`; only configured Git markets have upgrade snapshots.
            if marketplace != "openai"
                && marketplace != "openai-curated-remote"
                && marketplace != "openai-primary-runtime"
            {
                run(
                    codex_command(
                        &installation,
                        home,
                        &[
                            "plugin",
                            "marketplace",
                            "upgrade",
                            "--json",
                            input(marketplace)?,
                        ],
                    ),
                    cancelled,
                    300,
                )?;
            }
            args.extend(["plugin", "add", "--json", id]);
        }
        ToolAction::MarketplacesRefresh => {
            args.extend(["plugin", "marketplace", "list", "--json"]);
            list = Some("marketplaces");
        }
        ToolAction::MarketplaceAdd { source } => {
            args.extend(["plugin", "marketplace", "add", "--json", input(source)?])
        }
        ToolAction::MarketplaceUpdate { name } => {
            args.extend(["plugin", "marketplace", "upgrade", "--json"]);
            if !name.is_empty() {
                args.push(input(name)?);
            }
        }
        ToolAction::MarketplaceRemove { name } => {
            args.extend(["plugin", "marketplace", "remove", "--json", input(name)?])
        }
        ToolAction::Login => {
            args.push("login");
            json_output = false;
        }
        ToolAction::McpLogin { name } => {
            args.extend(["mcp", "login", input(name)?]);
            json_output = false;
        }
        ToolAction::McpLogout { name } => {
            args.extend(["mcp", "logout", input(name)?]);
            json_output = false;
        }
        _ => bail!("不支持的 CLI 操作"),
    }
    let output = run(codex_command(&installation, home, &args), cancelled, 300)?;
    if json_output {
        strict_json(&output, list)
    } else {
        Ok(json!({"message": output}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_banner_and_wrong_shape_instead_of_erasing_lists() {
        assert!(strict_json("warning\n{}", Some("plugins")).is_err());
        assert!(strict_json("{}", Some("marketplaces")).is_err());
        assert!(strict_json(r#"{"installed":[],"available":[]}"#, Some("plugins")).is_ok());
    }
    #[test]
    fn parses_wsl_home_without_shell_interpolation() {
        assert_eq!(
            wsl_home(Path::new(r"\\wsl.localhost\Ubuntu\home\user\.codex")),
            Some(("Ubuntu".into(), "/home/user/.codex".into()))
        );
        assert!(input("--config=malicious").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn cancelled_command_is_not_launched() {
        let cancelled = AtomicBool::new(true);
        assert!(run(Command::new("does-not-exist"), &cancelled, 1)
            .unwrap_err()
            .to_string()
            .contains("取消"));
    }
    #[cfg(unix)]
    #[test]
    fn times_out_process_group_and_keeps_output_bounded() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & wait"]);
        let start = Instant::now();
        assert!(run(command, &AtomicBool::new(false), 1)
            .unwrap_err()
            .to_string()
            .contains("超时"));
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}
