//! Select the live Codex database and preserve it with SQLite's own snapshot
//! and transaction mechanisms, including databases outside CODEX_HOME.
use codex_companion_core::{atomic_write_private_file, CompanionError, Result};
use rusqlite::{backup::StepResult, Connection, OpenFlags};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use toml_edit::DocumentMut;

pub(super) const SNAPSHOT_DIR: &str = "sqlite-state";

pub(super) fn database_path(codex_dir: &Path) -> Result<PathBuf> {
    let config_path = codex_dir.join("config.toml");
    let config = match fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(CompanionError::io(&config_path, error)),
    };
    let sqlite_home = std::env::var("CODEX_SQLITE_HOME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    resolve_path(
        codex_dir,
        &config,
        sqlite_home.as_deref(),
        home.as_deref(),
        cwd.as_deref(),
    )
}

fn resolve_path(
    codex_dir: &Path,
    config: &str,
    env_home: Option<&Path>,
    user_home: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<PathBuf> {
    let doc = config
        .parse::<DocumentMut>()
        .map_err(|error| invalid(format!("Codex config TOML 无法解析: {error}")))?;
    let configured = doc
        .get("sqlite_home")
        .map(|item| {
            item.as_str()
                .ok_or_else(|| invalid("sqlite_home 必须是目录路径"))
        })
        .transpose()?
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let explicit = configured
        .map(Path::new)
        .or_else(|| env_home.filter(|path| !path.as_os_str().is_empty()));
    if let Some(path) = explicit {
        let text = path.to_string_lossy();
        let expanded = if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
            let home = user_home.ok_or(CompanionError::HomeDirUnavailable)?;
            home.join(text.get(2..).unwrap_or_default())
        } else if path.is_absolute() {
            path.to_path_buf()
        } else {
            // Config paths belong to the config layer; environment paths
            // follow Codex's resolved working directory instead.
            let base = if configured.is_some() {
                codex_dir
            } else {
                cwd.ok_or_else(|| invalid("无法解析 CODEX_SQLITE_HOME 相对路径的工作目录"))?
            };
            base.join(path)
        };
        // An explicit location is authoritative even if absent. Never mutate
        // a stale root copy when Codex has selected another database.
        return Ok(expanded.join(super::CODEX_STATE_DB_FILENAME));
    }
    let desktop = codex_dir
        .join("sqlite")
        .join(super::CODEX_STATE_DB_FILENAME);
    Ok(if desktop.exists() {
        desktop
    } else {
        codex_dir.join(super::CODEX_STATE_DB_FILENAME)
    })
}

fn invalid(message: impl Into<String>) -> CompanionError {
    CompanionError::InvalidConfig(message.into())
}

/// Closing an uncommitted connection rolls back its SQLite transaction before
/// the caller restores history/plugin files. The backup is never copied onto
/// a live database or its WAL files.
pub(super) fn begin(path: &Path, backup_root: &Path) -> Result<Connection> {
    let canonical = path
        .canonicalize()
        .map_err(|error| CompanionError::io(path, error))?;
    if !canonical.is_file() {
        return Err(invalid("Codex SQLite 路径不是普通文件"));
    }
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", canonical.display()));
        match side.symlink_metadata() {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("Codex SQLite 附属文件不是普通文件，未修改数据库"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(CompanionError::io(&side, error)),
        }
    }
    let connection = Connection::open_with_flags(&canonical, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| invalid(format!("无法打开 Codex SQLite: {error}")))?;
    connection
        .busy_timeout(Duration::from_millis(500))
        .map_err(|error| invalid(error.to_string()))?;
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; BEGIN IMMEDIATE;")
        .map_err(|error| invalid(format!("Codex SQLite 正忙，未修改数据库: {error}")))?;

    let directory = backup_root.join(SNAPSHOT_DIR);
    fs::create_dir(&directory).map_err(|error| CompanionError::io(&directory, error))?;
    let temporary = tempfile::Builder::new()
        .prefix("snapshot-")
        .suffix(".sqlite")
        .tempfile_in(&directory)
        .map_err(|error| CompanionError::io(&directory, error))?;
    // A second read connection can read the consistent committed state while
    // BEGIN IMMEDIATE prevents other writers from racing this repair.
    let source = Connection::open_with_flags(&canonical, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| invalid(format!("无法读取 SQLite 备份源: {error}")))?;
    let mut snapshot =
        Connection::open(temporary.path()).map_err(|error| invalid(error.to_string()))?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut snapshot)
            .map_err(|error| invalid(error.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match backup
                .step(256)
                .map_err(|error| invalid(format!("SQLite 备份失败: {error}")))?
            {
                StepResult::Done => break,
                StepResult::More if Instant::now() < deadline => {}
                _ => return Err(invalid("SQLite 备份未完成，未修改数据库，请稍后重试")),
            }
        }
    }
    drop(snapshot);
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| CompanionError::io(temporary.path(), error))?;
    temporary
        .persist(directory.join(super::CODEX_STATE_DB_FILENAME))
        .map_err(|error| CompanionError::io(&directory, error.error))?;
    let manifest = serde_json::to_vec_pretty(
        &serde_json::json!({"database": canonical, "format": "sqlite-online-backup"}),
    )
    .map_err(|error| invalid(error.to_string()))?;
    atomic_write_private_file(&directory.join("source.json"), &manifest)?;
    Ok(connection)
}

pub(super) fn commit(connection: Connection) -> Result<()> {
    connection
        .execute_batch("COMMIT")
        .map_err(|error| invalid(format!("SQLite 修复提交失败: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_prefer_explicit_then_desktop_and_never_fall_back_from_missing_explicit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::create_dir(dir.join("sqlite")).unwrap();
        fs::write(dir.join("state_5.sqlite"), b"old").unwrap();
        fs::write(dir.join("sqlite/state_5.sqlite"), b"live").unwrap();
        assert_eq!(
            resolve_path(dir, "", None, None, Some(dir)).unwrap(),
            dir.join("sqlite/state_5.sqlite")
        );
        assert_eq!(
            resolve_path(
                dir,
                "sqlite_home='chosen'",
                Some(Path::new("ignored")),
                None,
                None
            )
            .unwrap(),
            dir.join("chosen/state_5.sqlite")
        );
        assert_eq!(
            resolve_path(dir, "", Some(Path::new("env")), None, Some(dir)).unwrap(),
            dir.join("env/state_5.sqlite")
        );
        assert_eq!(
            resolve_path(dir, "sqlite_home='~/chosen'", None, Some(dir), None).unwrap(),
            dir.join("chosen/state_5.sqlite")
        );
        assert!(resolve_path(dir, "sqlite_home=4", None, None, None).is_err());
    }

    #[test]
    fn relative_environment_uses_working_directory_but_config_uses_codex_directory() {
        let codex_home = tempfile::tempdir().unwrap();
        let working = tempfile::tempdir().unwrap();
        let env_path = Some(Path::new("sqlite-env"));
        assert_eq!(
            resolve_path(codex_home.path(), "", env_path, None, Some(working.path())).unwrap(),
            working.path().join("sqlite-env/state_5.sqlite")
        );
        assert_eq!(
            resolve_path(
                codex_home.path(),
                "sqlite_home='sqlite-config'",
                env_path,
                None,
                Some(working.path())
            )
            .unwrap(),
            codex_home.path().join("sqlite-config/state_5.sqlite")
        );
        assert!(resolve_path(codex_home.path(), "", env_path, None, None).is_err());
    }

    #[test]
    fn external_wal_snapshot_and_rollback_preserve_only_selected_database() {
        let external = tempfile::tempdir().unwrap();
        let backups = tempfile::tempdir().unwrap();
        let path = external.path().join("state_5.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE threads(id TEXT, model_provider TEXT); INSERT INTO threads VALUES('s1','openai');").unwrap();
        fs::write(external.path().join("untouched"), "keep").unwrap();
        let transaction = begin(&path, backups.path()).unwrap();
        transaction
            .execute("UPDATE threads SET model_provider='test'", [])
            .unwrap();
        drop(transaction);
        let provider: String = writer
            .query_row("SELECT model_provider FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(provider, "openai");
        let snapshot = Connection::open(
            backups
                .path()
                .join(SNAPSHOT_DIR)
                .join(super::super::CODEX_STATE_DB_FILENAME),
        )
        .unwrap();
        assert_eq!(
            snapshot
                .query_row("SELECT model_provider FROM threads", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "openai"
        );
        assert_eq!(
            fs::read_to_string(external.path().join("untouched")).unwrap(),
            "keep"
        );
    }

    fn initialize_database(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT, cwd TEXT, rollout_path TEXT); INSERT INTO threads VALUES('s1','openai','','');").unwrap();
        db
    }

    fn provider(db: &Connection) -> String {
        db.query_row("SELECT model_provider FROM threads", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn repair_updates_live_subdirectory_and_external_database_without_touching_stale_root() {
        for external_home in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let external = tempfile::tempdir().unwrap();
            let stale = initialize_database(&root.path().join("state_5.sqlite"));
            let selected_dir = if external_home {
                external.path().to_path_buf()
            } else {
                root.path().join("sqlite")
            };
            fs::create_dir_all(&selected_dir).unwrap();
            let selected = initialize_database(&selected_dir.join("state_5.sqlite"));
            if external_home {
                fs::write(
                    root.path().join("config.toml"),
                    format!("sqlite_home = '{}'\n", selected_dir.display()),
                )
                .unwrap();
            }
            let result = super::super::repair_state(codex_companion_core::RepairOptions {
                codex_dir: root.path().into(),
                history: true,
                plugins: false,
                dry_run: false,
                target_provider_id: Some("test-provider".into()),
            })
            .unwrap();
            assert_eq!(result.migrated_state_rows, 1);
            assert_eq!(provider(&selected), "test-provider");
            assert_eq!(provider(&stale), "openai");
            let snapshot = Connection::open(
                result
                    .backup_root
                    .unwrap()
                    .join(SNAPSHOT_DIR)
                    .join("state_5.sqlite"),
            )
            .unwrap();
            assert_eq!(provider(&snapshot), "openai");
        }
    }

    #[test]
    fn failing_external_database_repair_rolls_back_history_and_database_together() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("config.toml"),
            format!("sqlite_home = '{}'\n", external.path().display()),
        )
        .unwrap();
        fs::create_dir(root.path().join("sessions")).unwrap();
        let history_path = root.path().join("sessions/session.jsonl");
        let history = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n";
        fs::write(&history_path, history).unwrap();
        let db = initialize_database(&external.path().join("state_5.sqlite"));
        db.execute_batch("CREATE TRIGGER reject_changes BEFORE UPDATE ON threads BEGIN SELECT RAISE(ABORT, 'test failure'); END;").unwrap();
        let error = super::super::repair_state(codex_companion_core::RepairOptions {
            codex_dir: root.path().into(),
            history: true,
            plugins: false,
            dry_run: false,
            target_provider_id: Some("test-provider".into()),
        })
        .unwrap_err();
        assert!(error.to_string().contains("回滚"));
        assert_eq!(provider(&db), "openai");
        assert_eq!(fs::read_to_string(history_path).unwrap(), history);
        assert!(!root.path().join(SNAPSHOT_DIR).exists());
    }
}
