//! User-initiated Codex management. Reading the page never installs or contacts a service.
#[path = "codex_tools_cli.rs"]
mod cli;
#[path = "codex_tools_mcp.rs"]
mod mcp;
#[path = "codex_tools_skills.rs"]
mod skills;

use anyhow::{bail, Context, Result};
use codex_companion_core::{atomic_write_private_file, ConfigStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};

pub use cli::resolve_cli;
pub(crate) use cli::wsl_home;
pub use cli::CliInstallation;
pub use mcp::McpSnapshot;
pub use skills::{SkillEntry, SkillRepository};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsSnapshot {
    pub cli: Option<CliInstallation>,
    pub plugins: Option<Value>,
    pub marketplaces: Option<Value>,
    pub repositories: Vec<SkillRepository>,
    pub skills: Vec<SkillEntry>,
    pub token_hosts: Vec<String>,
    pub mcp: McpSnapshot,
    pub tasks: Vec<ToolTask>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRequest {
    pub codex_dir: PathBuf,
    pub action: ToolAction,
}

#[derive(Clone, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolAction {
    AcknowledgeInterrupted,
    CliCheck,
    CliInstall,
    CliUpdate,
    PluginsRefresh,
    PluginInstall { id: String },
    PluginUpdate { id: String },
    PluginRemove { id: String },
    PluginEnabled { id: String, enabled: bool },
    Login,
    MarketplacesRefresh,
    MarketplaceAdd { source: String },
    MarketplaceUpdate { name: String },
    MarketplaceRemove { name: String },
    RepositoryAdd { url: String, branch: Option<String> },
    RepositoryRefresh { id: String },
    RepositoryRemove { id: String },
    HostToken { host: String, token: Option<String> },
    SkillInstall { repository: String, path: String },
    SkillUpdate { name: String },
    SkillRemove { name: String },
    McpPreview { text: String },
    McpLink { servers: Value },
    McpSave { servers: Value, revision: String },
    McpRemove { name: String, revision: String },
    McpTest { name: String },
    McpLogin { name: String },
    McpLogout { name: String },
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolTask {
    pub id: String,
    pub codex_dir: PathBuf,
    pub state: String,
    pub result: Option<Value>,
    pub error: Option<String>,
}

struct TaskRecord {
    task: ToolTask,
    cancelled: Arc<AtomicBool>,
}
// Persist only lifecycle metadata. Actions, output, errors and MCP/token values stay in memory.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskJournal {
    id: String,
    codex_dir: PathBuf,
    state: String,
}
const INTERRUPTED_MESSAGE: &str = "应用在上次任务结束前退出，执行结果尚未确认；不会自动重试。请先核对安装或配置状态，再确认继续。";

fn journal_path(data: &Path, home: &Path) -> PathBuf {
    data.join("private/codex-tools-tasks").join(format!(
        "{}.json",
        digest(home.to_string_lossy().as_bytes())
    ))
}
fn journal_lock(data: &Path, home: &Path) -> Result<std::fs::File> {
    let path = journal_path(data, home).with_extension("lock");
    std::fs::create_dir_all(path.parent().unwrap())?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.try_lock()
        .context("此 Codex 目录仍有任务由其他应用进程执行，请等待其结束")?;
    Ok(file)
}
fn save_journal(data: &Path, task: &ToolTask) -> Result<()> {
    write_json(
        &journal_path(data, &task.codex_dir),
        &TaskJournal {
            id: task.id.clone(),
            codex_dir: task.codex_dir.clone(),
            state: task.state.clone(),
        },
    )
}
fn restore_journal(
    data: &Path,
    home: &Path,
    registry: &mut BTreeMap<String, TaskRecord>,
) -> Result<()> {
    let path = journal_path(data, home);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let journal: TaskJournal =
        serde_json::from_slice(&bytes).context("无法读取工具任务恢复记录")?;
    if journal.codex_dir != home {
        bail!("工具任务恢复记录的目录不匹配");
    }
    if registry.contains_key(&journal.id) {
        return Ok(());
    }
    let interrupted = matches!(journal.state.as_str(), "running" | "interrupted");
    registry.insert(
        journal.id.clone(),
        TaskRecord {
            task: ToolTask {
                id: journal.id,
                codex_dir: journal.codex_dir,
                state: if interrupted {
                    "interrupted".into()
                } else {
                    journal.state
                },
                result: None,
                error: interrupted.then(|| INTERRUPTED_MESSAGE.into()),
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    Ok(())
}
static TASKS: OnceLock<Mutex<BTreeMap<String, TaskRecord>>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
fn tasks() -> &'static Mutex<BTreeMap<String, TaskRecord>> {
    TASKS.get_or_init(Mutex::default)
}

pub async fn snapshot(store: &ConfigStore, codex_dir: PathBuf) -> Result<ToolsSnapshot> {
    let data_dir = store.data_dir();
    tokio::task::spawn_blocking(move || {
        validate_home(&codex_dir)?;
        let cache = read_json(&cache_path(&data_dir, &codex_dir)).unwrap_or(json!({}));
        let (repositories, installed) = skills::snapshot(&data_dir, &codex_dir)?;
        let task_list = {
            let mut registry = tasks().lock().unwrap();
            restore_journal(&data_dir, &codex_dir, &mut registry)?;
            registry
                .values()
                .filter(|entry| entry.task.codex_dir == codex_dir)
                .map(|entry| entry.task.clone())
                .collect()
        };
        Ok(ToolsSnapshot {
            cli: cli::resolve(&codex_dir, &AtomicBool::new(false))?,
            plugins: cache.get("plugins").cloned(),
            marketplaces: cache.get("marketplaces").cloned(),
            repositories,
            skills: installed,
            token_hosts: skills::token_hosts(&data_dir)?,
            mcp: mcp::snapshot(&codex_dir)?,
            tasks: task_list,
        })
    })
    .await?
}

pub async fn start(store: &ConfigStore, request: ToolRequest) -> Result<ToolTask> {
    validate_home(&request.codex_dir)?;
    let data_dir = store.data_dir();
    let mut registry = tasks().lock().unwrap();
    let journal_guard = journal_lock(&data_dir, &request.codex_dir)?;
    restore_journal(&data_dir, &request.codex_dir, &mut registry)?;
    if registry
        .values()
        .any(|entry| entry.task.codex_dir == request.codex_dir && entry.task.state == "running")
    {
        bail!("此 Codex 目录已有任务运行，请等待或取消后重试");
    }
    if matches!(request.action, ToolAction::AcknowledgeInterrupted) {
        let entry = registry
            .values_mut()
            .find(|entry| {
                entry.task.codex_dir == request.codex_dir && entry.task.state == "interrupted"
            })
            .context("没有待确认的中断任务")?;
        let mut acknowledged = entry.task.clone();
        acknowledged.state = "succeeded".into();
        acknowledged.error = None;
        acknowledged.result = Some(json!({"message":"已确认上次任务状态；不会重新执行该任务"}));
        save_journal(&data_dir, &acknowledged)?;
        entry.task = acknowledged.clone();
        return Ok(acknowledged);
    }
    if registry
        .values()
        .any(|entry| entry.task.codex_dir == request.codex_dir && entry.task.state == "interrupted")
    {
        bail!(INTERRUPTED_MESSAGE);
    }
    // Keep recent terminal results without growing the daemon for its entire lifetime.
    if registry.len() >= 64 {
        if let Some(id) = registry
            .iter()
            .find(|(_, item)| !matches!(item.task.state.as_str(), "running" | "interrupted"))
            .map(|(id, _)| id.clone())
        {
            registry.remove(&id);
        }
    }
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    );
    let task = ToolTask {
        id: id.clone(),
        codex_dir: request.codex_dir.clone(),
        state: "running".into(),
        result: None,
        error: None,
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    save_journal(&data_dir, &task)?;
    registry.insert(
        id.clone(),
        TaskRecord {
            task: task.clone(),
            cancelled: cancelled.clone(),
        },
    );
    drop(registry);
    tokio::spawn(async move {
        let _journal_guard = journal_guard;
        let execution_data = data_dir.clone();
        let outcome =
            tokio::task::spawn_blocking(move || execute(&execution_data, request, &cancelled))
                .await;
        let mut registry = tasks().lock().unwrap();
        if let Some(entry) = registry.get_mut(&id) {
            match outcome {
                Ok(Ok(result)) => {
                    entry.task.state = "succeeded".into();
                    entry.task.result = Some(result);
                }
                Ok(Err(error)) => {
                    entry.task.state = if entry.cancelled.load(Ordering::Relaxed) {
                        "cancelled"
                    } else {
                        "failed"
                    }
                    .into();
                    entry.task.error = Some(format!("{error:#}"));
                }
                Err(error) => {
                    entry.task.state = "failed".into();
                    entry.task.error = Some(error.to_string());
                }
            }
            if let Err(error) = save_journal(&data_dir, &entry.task) {
                entry.task.state = "interrupted".into();
                entry.task.error = Some(format!(
                    "操作可能已完成，但无法保存任务状态：{error}。请核对后确认继续。"
                ));
            }
        }
    });
    Ok(task)
}

pub fn task(task_id: &str) -> Result<ToolTask> {
    tasks()
        .lock()
        .unwrap()
        .get(task_id)
        .map(|entry| entry.task.clone())
        .context("任务不存在或已过期")
}
pub fn cancel(task_id: &str) -> Result<ToolTask> {
    let registry = tasks().lock().unwrap();
    let entry = registry.get(task_id).context("任务不存在或已过期")?;
    entry.cancelled.store(true, Ordering::Relaxed);
    Ok(entry.task.clone())
}

fn execute(data: &Path, request: ToolRequest, cancelled: &AtomicBool) -> Result<Value> {
    check_cancelled(cancelled)?;
    let home = request.codex_dir;
    match request.action {
        ToolAction::AcknowledgeInterrupted => bail!("恢复确认必须通过任务入口执行"),
        ToolAction::HostToken { host, token } => skills::set_token(data, &host, token),
        ToolAction::RepositoryAdd { url, branch } => {
            skills::add_repository(data, &url, branch, cancelled)
        }
        ToolAction::RepositoryRefresh { id } => skills::refresh_repository(data, &id, cancelled),
        ToolAction::RepositoryRemove { id } => skills::remove_repository(data, &id),
        ToolAction::SkillInstall { repository, path } => {
            skills::install(data, &home, &repository, &path, cancelled)
        }
        ToolAction::SkillUpdate { name } => skills::update(data, &home, &name, cancelled),
        ToolAction::SkillRemove { name } => skills::remove(data, &home, &name),
        ToolAction::McpPreview { text } => mcp::preview(&home, &text),
        ToolAction::McpLink { servers } => mcp::link(servers),
        ToolAction::McpSave { servers, revision } => mcp::save(&home, servers, &revision),
        ToolAction::McpRemove { name, revision } => mcp::remove(&home, &name, &revision),
        ToolAction::McpTest { name } => mcp::test(&home, &name, cancelled),
        ToolAction::PluginEnabled { id, enabled } => mcp::plugin_enabled(&home, &id, enabled),
        action => {
            let result = cli::execute(&home, &action, cancelled)?;
            let key = match action {
                ToolAction::PluginsRefresh => Some("plugins"),
                ToolAction::MarketplacesRefresh => Some("marketplaces"),
                _ => None,
            };
            if let Some(key) = key {
                let path = cache_path(data, &home);
                let mut cache = read_json(&path).unwrap_or(json!({}));
                cache[key] = result.clone();
                write_json(&path, &cache)?;
            }
            Ok(result)
        }
    }
}

fn validate_home(home: &Path) -> Result<()> {
    if !home.is_absolute()
        || home.parent().is_none()
        || home
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("Codex 配置目录必须是绝对路径，不能是文件系统根目录或包含上级路径");
    }
    if home.exists() && !home.is_dir() {
        bail!("Codex 配置目录指向一个文件");
    }
    Ok(())
}
fn cache_path(data: &Path, home: &Path) -> PathBuf {
    data.join("codex-tools").join(format!(
        "cache-{}.json",
        digest(home.to_string_lossy().as_bytes())
    ))
}
fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    Ok(atomic_write_private_file(
        path,
        &serde_json::to_vec_pretty(value)?,
    )?)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        bail!("操作已取消");
    }
    Ok(())
}

fn network_task<T>(
    cancelled: &AtomicBool,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::pin!(future);
        loop {
            tokio::select! {
                result = &mut future => return result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => check_cancelled(cancelled)?,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_task_requires_acknowledgement_and_never_replays_install() {
        let root = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(root.path().join("data/config.json"));
        let home = root.path().join("missing codex home");
        let prior = ToolTask {
            id: format!("fixture-{}", digest(home.to_string_lossy().as_bytes())),
            codex_dir: home.clone(),
            state: "running".into(),
            result: Some(json!({"token":"private-result-secret"})),
            error: Some("private-error-secret".into()),
        };
        save_journal(&store.data_dir(), &prior).unwrap();
        let saved = std::fs::read_to_string(journal_path(&store.data_dir(), &home)).unwrap();
        assert!(!saved.contains("secret"));
        let failure = start(
            &store,
            ToolRequest {
                codex_dir: home.clone(),
                action: ToolAction::CliInstall,
            },
        )
        .await
        .err()
        .unwrap();
        assert!(failure.to_string().contains("不会自动重试"));
        assert!(!home.exists());
        assert_eq!(task(&prior.id).unwrap().state, "interrupted");
        let acknowledged = start(
            &store,
            ToolRequest {
                codex_dir: home.clone(),
                action: ToolAction::AcknowledgeInterrupted,
            },
        )
        .await
        .unwrap();
        assert_eq!(acknowledged.state, "succeeded");
        assert!(!home.exists());
        let mut restored = BTreeMap::new();
        restore_journal(&store.data_dir(), &home, &mut restored).unwrap();
        assert_eq!(restored[&prior.id].task.state, "succeeded");
        assert!(restored[&prior.id].task.result.is_none());
    }

    #[test]
    fn empty_home_snapshot_does_not_create_configuration_or_skills() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("absent home");
        validate_home(&home).unwrap();
        assert!(mcp::snapshot(&home)
            .unwrap()
            .servers
            .as_object()
            .unwrap()
            .is_empty());
        let (repositories, installed) = skills::snapshot(&root.path().join("data"), &home).unwrap();
        assert!(repositories.is_empty() && installed.is_empty());
        assert!(!home.exists());
        assert!(validate_home(Path::new("")).is_err());
        assert!(validate_home(Path::new("/")).is_err());
        assert!(validate_home(&home.join("../other")).is_err());
    }
}
