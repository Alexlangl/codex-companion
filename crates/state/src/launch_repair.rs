//! Startup only follows SQLite. Old rollout files remain an explicit repair task.
use super::*;
use rusqlite::OpenFlags;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRepairProgress {
    pub database_path: PathBuf,
    pub target_provider_id: String,
    pub migrated_rows: usize,
    pub completed_at: String,
}

fn progress_path(root: &Path) -> PathBuf {
    root.join("backups/codex-companion/launch-repair-progress.json")
}

pub(super) fn read_progress(root: &Path) -> Result<Option<LaunchRepairProgress>> {
    let path = progress_path(root);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| CompanionError::json(&path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CompanionError::io(path, e)),
    }
}

pub(super) fn record_progress(outcome: &RepairOutcome) -> Result<()> {
    let progress = LaunchRepairProgress {
        database_path: sqlite_repair::database_path(&outcome.plan.codex_dir)?,
        target_provider_id: outcome.plan.target_provider_id.clone(),
        migrated_rows: outcome.migrated_state_rows,
        completed_at: chrono::Utc::now().to_rfc3339(),
    };
    let path = progress_path(&outcome.plan.codex_dir);
    let bytes = serde_json::to_vec_pretty(&progress).map_err(|e| CompanionError::json(&path, e))?;
    atomic_write_private_file(&path, &bytes)
}

pub(super) fn pending_rows(path: &Path, target: &str) -> Result<usize> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| CompanionError::InvalidConfig(format!("SQLite: {e}")))?;
    if !sqlite_table_has_column(&db, "threads", "model_provider")? {
        return Ok(0);
    }
    db.query_row(
        "SELECT COUNT(*) FROM threads WHERE model_provider <> ?1",
        [target],
        |r| r.get(0),
    )
    .map_err(|e| CompanionError::InvalidConfig(format!("SQLite: {e}")))
}

pub(super) fn migrate_pending(db: &Connection, target: &str) -> Result<usize> {
    if !sqlite_table_has_column(db, "threads", "model_provider")? {
        return Ok(0);
    }
    // One incremental update, including rows created since the previous launch.
    // Do not cache completion by mtime: live WAL may contain newer rows.
    db.execute(
        "UPDATE threads SET model_provider = ?1 WHERE model_provider <> ?1",
        [target],
    )
    .map_err(|e| CompanionError::InvalidConfig(format!("SQLite: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launch_ignores_old_rollouts_and_migrates_only_new_index_rows() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sessions")).unwrap();
        let rollout = root.path().join("sessions/bad.jsonl");
        fs::write(&rollout, b"this is deliberately not JSON\n").unwrap();
        let db = Connection::open(root.path().join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT, model_provider TEXT, cwd TEXT, rollout_path TEXT); INSERT INTO threads VALUES ('a','old','','');").unwrap();
        let options = |dry_run| RepairOptions {
            codex_dir: root.path().into(),
            history: true,
            plugins: true,
            dry_run,
            target_provider_id: Some("new".into()),
        };
        let preview = repair_state_for_launch(options(true)).unwrap();
        assert_eq!(preview.plan.history_files, 0);
        assert_eq!(preview.plan.state_rows, 1);
        assert!(!progress_path(root.path()).exists());
        assert_eq!(
            repair_state_for_launch(options(false))
                .unwrap()
                .migrated_state_rows,
            1
        );
        assert_eq!(
            repair_state_for_launch(options(false))
                .unwrap()
                .migrated_state_rows,
            0
        );
        db.execute("INSERT INTO threads VALUES ('b','old','','')", [])
            .unwrap();
        assert_eq!(
            repair_state_for_launch(options(false))
                .unwrap()
                .migrated_state_rows,
            1
        );
        assert_eq!(
            fs::read(rollout).unwrap(),
            b"this is deliberately not JSON\n"
        );
        assert_eq!(
            read_progress(root.path()).unwrap().unwrap().migrated_rows,
            1
        );
    }
}
