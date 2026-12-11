//! Local-only, cancellable transcript reading and incremental full-text search.
use codex_companion_core::{CompanionError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::BufRead,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
};

const MAX_RECORD: usize = 4 * 1024 * 1024;
const MAX_TEXT: usize = 16 * 1024 * 1024;
static SEARCHES: OnceLock<Mutex<BTreeMap<String, Arc<AtomicBool>>>> = OnceLock::new();
pub fn search_token(id: &str) -> Result<Arc<AtomicBool>> {
    if id.is_empty() || id.len() > 128 {
        return Err(invalid("搜索任务 ID 无效"));
    }
    let mut searches = SEARCHES
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| invalid("搜索锁不可用"))?;
    if searches.len() > 128 {
        searches.retain(|_, token| Arc::strong_count(token) > 1);
    }
    Ok(searches
        .entry(id.into())
        .or_insert_with(|| Arc::new(AtomicBool::new(false)))
        .clone())
}
pub fn cancel_search(id: &str) -> Result<()> {
    search_token(id)?.store(true, Ordering::Relaxed);
    Ok(())
}
fn check(token: &AtomicBool) -> Result<()> {
    if token.load(Ordering::Relaxed) {
        Err(invalid("搜索已取消"))
    } else {
        Ok(())
    }
}
fn invalid(s: &str) -> CompanionError {
    CompanionError::InvalidConfig(s.into())
}
fn database(e: rusqlite::Error) -> CompanionError {
    invalid(&format!("会话全文索引: {e}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTimelineEntry {
    pub index: usize,
    pub timestamp: Option<String>,
    pub kind: String,
    pub text: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContentPage {
    pub path: PathBuf,
    pub entries: Vec<SessionTimelineEntry>,
    pub next_offset: Option<usize>,
    pub truncated: bool,
}

fn validated_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .map_err(|e| CompanionError::io(path, e))?;
    let allowed = ["sessions", "archived_sessions"]
        .iter()
        .filter_map(|s| root.join(s).canonicalize().ok())
        .any(|base| path.starts_with(base));
    if !allowed
        || !(path.to_string_lossy().ends_with(".jsonl")
            || path.to_string_lossy().ends_with(".jsonl.zst"))
    {
        return Err(invalid("只能读取当前 Codex 数据目录内的会话文件"));
    }
    Ok(path)
}

fn visible_text(value: &Value) -> Option<(String, String)> {
    let payload = value.get("payload")?;
    match value["type"].as_str()? {
        "response_item" => match payload["type"].as_str()? {
            "message" if payload["channel"] != "analysis" && payload["channel"] != "summary" => {
                let role = payload["role"].as_str()?;
                if !matches!(role, "user" | "assistant") {
                    return None;
                }
                let text = payload["content"]
                    .as_array()?
                    .iter()
                    .filter_map(|part| {
                        part["text"].as_str().filter(|_| {
                            matches!(
                                part["type"].as_str(),
                                Some("input_text" | "output_text" | "text")
                            )
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((role.into(), text))
            }
            "function_call" | "custom_tool_call" => Some((
                "tool".into(),
                format!(
                    "{}\n{}",
                    payload["name"].as_str().unwrap_or("tool"),
                    payload
                        .get("arguments")
                        .or_else(|| payload.get("input"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            )),
            "function_call_output" | "custom_tool_call_output" => Some((
                "tool_result".into(),
                payload["output"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| payload["output"].to_string()),
            )),
            _ => None,
        },
        "event_msg" => match payload["type"].as_str()? {
            "user_message" => Some(("user".into(), payload["message"].as_str()?.into())),
            "agent_message"
                if payload["channel"] != "analysis" && payload["channel"] != "summary" =>
            {
                Some(("assistant".into(), payload["message"].as_str()?.into()))
            }
            name if name.starts_with("goal_")
                || name == "goal"
                || name == "thread_goal_updated" =>
            {
                Some(("goal".into(), payload.to_string()))
            }
            "task_started" | "task_complete" | "turn_aborted" => {
                Some(("turn".into(), payload.to_string()))
            }
            _ => None,
        },
        "session_meta" => payload
            .get("goal")
            .filter(|v| !v.is_null())
            .map(|goal| ("goal".into(), goal.to_string())),
        _ => None,
    }
}

fn scan(
    path: &Path,
    token: &AtomicBool,
    mut accept: impl FnMut(SessionTimelineEntry) -> bool,
) -> Result<bool> {
    let mut reader = crate::session_reader::open(path)?;
    let mut record = Vec::new();
    let mut overflow = false;
    let mut truncated = false;
    let mut index = 0;
    let mut read_bytes = 0usize;
    // Codex writes one visible message both as event_msg and response_item. Pair
    // the two representations only; repeated real messages remain separate.
    let mut message_copies = std::collections::VecDeque::new();
    loop {
        check(token)?;
        let chunk = reader.fill_buf().map_err(|e| CompanionError::io(path, e))?;
        if chunk.is_empty() {
            break;
        }
        let len = chunk
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(chunk.len());
        let newline = chunk[len - 1] == b'\n';
        read_bytes += len;
        if read_bytes > 512 * 1024 * 1024 {
            truncated = true;
            break;
        }
        if !overflow && record.len() + len <= MAX_RECORD {
            record.extend_from_slice(&chunk[..len]);
        } else {
            overflow = true;
            truncated = true;
            record.clear();
        }
        reader.consume(len);
        if !newline {
            continue;
        }
        if !overflow {
            if let Ok(value) = serde_json::from_slice::<Value>(&record) {
                if value.pointer("/payload/type").and_then(Value::as_str) == Some("task_started") {
                    message_copies.clear();
                }
                if let Some((kind, mut text)) =
                    visible_text(&value).filter(|(_, t)| !t.trim().is_empty())
                {
                    let source = value["type"].as_str().unwrap_or_default().to_owned();
                    let fingerprint = format!("{:x}", Sha256::digest(text.as_bytes()));
                    let duplicate =
                        if matches!(kind.as_str(), "user" | "assistant") {
                            if let Some(position) = message_copies.iter().position(
                                |(old_kind, old_hash, old_source)| {
                                    old_kind == &kind
                                        && old_hash == &fingerprint
                                        && old_source != &source
                                },
                            ) {
                                message_copies.remove(position);
                                true
                            } else {
                                if message_copies.len() >= 128 {
                                    message_copies.pop_front();
                                }
                                message_copies.push_back((kind.clone(), fingerprint, source));
                                false
                            }
                        } else {
                            false
                        };
                    if text.len() > 64 * 1024 {
                        let mut n = 64 * 1024;
                        while !text.is_char_boundary(n) {
                            n -= 1;
                        }
                        text.truncate(n);
                        text.push_str("\n[内容过长，已截断]");
                        truncated = true;
                    }
                    if !duplicate {
                        let entry = SessionTimelineEntry {
                            index,
                            timestamp: value["timestamp"].as_str().map(str::to_owned),
                            kind,
                            text,
                        };
                        index += 1;
                        if !accept(entry) {
                            return Ok(truncated);
                        }
                    }
                }
            }
        }
        record.clear();
        overflow = false;
    }
    // An unterminated final record may still be being written by Codex; do not
    // treat it as a complete conversation entry.
    Ok(truncated)
}

pub fn content(
    root: &Path,
    path: &Path,
    offset: usize,
    limit: usize,
    request_id: &str,
) -> Result<SessionContentPage> {
    let path = validated_path(root, path)?;
    let token = search_token(request_id)?;
    let mut entries = Vec::new();
    let mut next_offset = None;
    let mut total = 0usize;
    let limit = limit.clamp(1, 10000);
    let truncated = scan(&path, &token, |entry| {
        if entry.index < offset {
            return true;
        }
        if entries.len() >= limit || total + entry.text.len() > MAX_TEXT {
            next_offset = Some(entry.index);
            return false;
        }
        total += entry.text.len();
        entries.push(entry);
        true
    })?;
    Ok(SessionContentPage {
        path,
        entries,
        next_offset,
        truncated,
    })
}

pub fn search(
    root: &Path,
    cache_dir: &Path,
    files: &[PathBuf],
    query: &str,
    token: &AtomicBool,
    rebuild: bool,
) -> Result<BTreeSet<PathBuf>> {
    check(token)?;
    std::fs::create_dir_all(cache_dir).map_err(|e| CompanionError::io(cache_dir, e))?;
    let lock_path = cache_dir.join("session-content.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| CompanionError::io(&lock_path, e))?;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                check(token)?;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(CompanionError::io(&lock_path, error))
            }
        }
    }
    if !rebuild {
        return search_index(root, cache_dir, files, query, token, false);
    }

    // Rebuild from source into a fresh database, even if the previous SQLite file
    // cannot be opened. Cancellation/failure must not destroy the last cache.
    let staging = tempfile::Builder::new()
        .prefix(".session-index-rebuild-")
        .tempdir_in(cache_dir)
        .map_err(|e| CompanionError::io(cache_dir, e))?;
    let result = search_index(root, staging.path(), files, query, token, true)?;
    check(token)?;
    let backup = tempfile::Builder::new()
        .prefix("session-index-previous-")
        .tempdir_in(cache_dir)
        .map_err(|e| CompanionError::io(cache_dir, e))?;
    let mut moved = Vec::new();
    let replace = (|| -> std::io::Result<()> {
        for name in [
            "session-content.sqlite3",
            "session-content.sqlite3-wal",
            "session-content.sqlite3-shm",
            "session-content.sqlite3-journal",
        ] {
            let source = cache_dir.join(name);
            if source.symlink_metadata().is_ok() {
                std::fs::rename(&source, backup.path().join(name))?;
                moved.push(name);
            }
        }
        std::fs::rename(
            staging.path().join("session-content.sqlite3"),
            cache_dir.join("session-content.sqlite3"),
        )
    })();
    if let Err(error) = replace {
        for name in moved.iter().rev() {
            if let Err(rollback) = std::fs::rename(backup.path().join(name), cache_dir.join(name)) {
                let saved = backup.keep();
                return Err(CompanionError::InvalidConfig(format!(
                    "索引替换失败：{error}；恢复失败：{rollback}。原缓存保留于 {}",
                    saved.display()
                )));
            }
        }
        return Err(CompanionError::io(cache_dir, error));
    }
    if !moved.is_empty() {
        let _ = backup.keep();
    }
    Ok(result)
}

fn search_index(
    root: &Path,
    cache_dir: &Path,
    files: &[PathBuf],
    query: &str,
    token: &AtomicBool,
    rebuild: bool,
) -> Result<BTreeSet<PathBuf>> {
    check(token)?;
    std::fs::create_dir_all(cache_dir).map_err(|e| CompanionError::io(cache_dir, e))?;
    let path = cache_dir.join("session-content.sqlite3");
    let mut db = Connection::open(&path).map_err(database)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CompanionError::io(&path, e))?;
    }
    db.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(database)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY,root TEXT,signature TEXT,text TEXT);
        CREATE VIRTUAL TABLE IF NOT EXISTS contents USING fts5(path UNINDEXED,text,tokenize='trigram');").map_err(database)?;
    // Canonical containment is checked even when callers already enumerated the
    // directory: symlinks must not add arbitrary local files to the text cache.
    for file in files {
        validated_path(root, file)?;
    }
    let root = root.to_string_lossy();
    for file in files {
        check(token)?;
        let metadata = std::fs::metadata(file).map_err(|e| CompanionError::io(file, e))?;
        let signature = format!("v2:{}:{:?}", metadata.len(), metadata.modified().ok());
        let name = file.to_string_lossy();
        let old: Option<String> = db
            .query_row(
                "SELECT signature FROM files WHERE path=?1",
                [name.as_ref()],
                |r| r.get(0),
            )
            .optional()
            .map_err(database)?;
        if !rebuild && old.as_deref() == Some(signature.as_str()) {
            continue;
        }
        let mut text = String::new();
        scan(file, token, |entry| {
            if text.len() + entry.text.len() > MAX_TEXT {
                return false;
            }
            text.push_str(&entry.text);
            text.push('\n');
            true
        })?;
        let tx = db.transaction().map_err(database)?;
        tx.execute("DELETE FROM contents WHERE path=?1", [name.as_ref()])
            .map_err(database)?;
        tx.execute(
            "INSERT INTO contents(path,text) VALUES (?1,?2)",
            params![name, text],
        )
        .map_err(database)?;
        tx.execute(
            "INSERT OR REPLACE INTO files VALUES (?1,?2,?3,?4)",
            params![name, root, signature, text],
        )
        .map_err(database)?;
        tx.commit().map_err(database)?;
    }
    check(token)?;
    let valid: BTreeSet<_> = files.iter().cloned().collect();
    let stale = {
        let mut statement = db
            .prepare("SELECT path FROM files WHERE root=?1")
            .map_err(database)?;
        let rows = statement
            .query_map([root.as_ref()], |row| row.get::<_, String>(0))
            .map_err(database)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(database)?
            .into_iter()
            .filter(|path| !valid.contains(&PathBuf::from(path)))
            .collect::<Vec<_>>()
    };
    if !stale.is_empty() {
        let transaction = db.transaction().map_err(database)?;
        for path in stale {
            check(token)?;
            transaction
                .execute("DELETE FROM contents WHERE path=?1", [&path])
                .map_err(database)?;
            transaction
                .execute(
                    "DELETE FROM files WHERE path=?1 AND root=?2",
                    params![path, root],
                )
                .map_err(database)?;
        }
        transaction.commit().map_err(database)?;
    }
    let rows = if query.chars().count() >= 3 {
        let mut stmt = db
            .prepare("SELECT path FROM contents WHERE contents MATCH ?1")
            .map_err(database)?;
        let term = format!("\"{}\"", query.replace('"', "\"\""));
        let rows = stmt
            .query_map([term], |r| r.get::<_, String>(0))
            .map_err(database)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(database)?;
        rows
    } else {
        let mut stmt = db
            .prepare("SELECT path FROM files WHERE root=?1 AND instr(lower(text),lower(?2))>0")
            .map_err(database)?;
        let rows = stmt
            .query_map(params![root, query], |r| r.get::<_, String>(0))
            .map_err(database)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(database)?;
        rows
    };
    Ok(rows
        .into_iter()
        .map(PathBuf::from)
        .filter(|path| valid.contains(path))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_rebuild_replaces_corruption_without_touching_session_source() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let cache = root.path().join("cache");
        std::fs::create_dir(&sessions).unwrap();
        std::fs::create_dir(&cache).unwrap();
        let file = sessions.join("rebuild.jsonl");
        write_records(
            &file,
            &[
                serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"recoverable fixture"}}),
            ],
        );
        let source = std::fs::read(&file).unwrap();
        let index = cache.join("session-content.sqlite3");
        let corrupt = b"corrupt cache fixture";
        std::fs::write(&index, corrupt).unwrap();
        assert!(search(
            root.path(),
            &cache,
            &[file.clone()],
            "recoverable",
            &AtomicBool::new(false),
            false
        )
        .is_err());
        assert!(search(
            root.path(),
            &cache,
            &[file.clone()],
            "recoverable",
            &AtomicBool::new(true),
            true
        )
        .is_err());
        assert_eq!(std::fs::read(&index).unwrap(), corrupt);
        let result = search(
            root.path(),
            &cache,
            &[file.clone()],
            "recoverable",
            &AtomicBool::new(false),
            true,
        )
        .unwrap();
        assert!(result.contains(&file));
        assert_eq!(std::fs::read(file).unwrap(), source);
        let previous = std::fs::read_dir(&cache)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("session-index-previous-")
            })
            .unwrap();
        assert_eq!(
            std::fs::read(previous.path().join("session-content.sqlite3")).unwrap(),
            corrupt
        );
    }
    #[test]
    fn full_text_updates_and_cancels_without_reading_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let path = sessions.join("a.jsonl");
        let write = |text: &str| {
            std::fs::write(&path,format!("{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"{text}\"}}}}\n")).unwrap()
        };
        write("压缩测试 first");
        let files = vec![path.clone()];
        let token = AtomicBool::new(false);
        assert_eq!(
            search(
                dir.path(),
                &dir.path().join("cache"),
                &files,
                "压缩",
                &token,
                false
            )
            .unwrap()
            .len(),
            1
        );
        write("second update");
        assert!(search(
            dir.path(),
            &dir.path().join("cache"),
            &files,
            "first",
            &token,
            false
        )
        .unwrap()
        .is_empty());
        assert_eq!(
            content(dir.path(), &path, 0, 20, "fixture-read")
                .unwrap()
                .entries[0]
                .text,
            "second update"
        );
        let outside = dir.path().join("auth.jsonl");
        std::fs::write(&outside, "secret").unwrap();
        assert!(content(dir.path(), &outside, 0, 20, "fixture-outside").is_err());
        token.store(true, Ordering::Relaxed);
        assert!(search(
            dir.path(),
            &dir.path().join("cache"),
            &files,
            "second",
            &token,
            false
        )
        .is_err());
    }

    fn write_records(path: &Path, records: &[Value]) {
        let text = records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn timeline_pairs_message_representations_and_pagination_exports_every_entry() {
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let path = sessions.join("messages.jsonl");
        write_records(
            &path,
            &[
                json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"one"}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"same request"}}),
                json!({"type":"event_msg","payload":{"type":"token_count","info":{}}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"same request"}]}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"visible reply"}]}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":"read_file","arguments":"{}"}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","message":"visible reply"}}),
                json!({"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"status":"active","objective":"test goal"}}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","channel":"summary","content":[{"type":"output_text","text":"private summary"}]}}),
                json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"two"}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"same request"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"same request"}]}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","message":"second reply"}}),
            ],
        );
        let all = content(root.path(), &path, 0, 100, "all-timeline").unwrap();
        assert_eq!(
            all.entries
                .iter()
                .filter(|entry| entry.kind == "user")
                .count(),
            2
        );
        assert_eq!(
            all.entries
                .iter()
                .filter(|entry| entry.text == "visible reply")
                .count(),
            1
        );
        assert!(all
            .entries
            .iter()
            .any(|entry| entry.kind == "goal" && entry.text.contains("test goal")));
        assert!(!all
            .entries
            .iter()
            .any(|entry| entry.text.contains("private summary")));
        let mut offset = 0;
        let mut exported = Vec::new();
        loop {
            let page = content(root.path(), &path, offset, 2, "paged-timeline").unwrap();
            exported.extend(
                page.entries
                    .into_iter()
                    .map(|entry| (entry.index, entry.text)),
            );
            match page.next_offset {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(
            exported,
            all.entries
                .into_iter()
                .map(|entry| (entry.index, entry.text))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn removes_deleted_index_records_without_touching_other_codex_roots() {
        use serde_json::json;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let token = AtomicBool::new(false);
        let seed = |root: &Path| {
            let directory = root.join("sessions");
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join("x.jsonl");
            write_records(
                &path,
                &[
                    json!({"type":"event_msg","payload":{"type":"user_message","message":"searchable body"}}),
                ],
            );
            search(
                root,
                cache.path(),
                std::slice::from_ref(&path),
                "searchable",
                &token,
                false,
            )
            .unwrap();
            path
        };
        let removed = seed(first.path());
        let retained = seed(second.path());
        std::fs::remove_file(&removed).unwrap();
        assert!(
            search(first.path(), cache.path(), &[], "searchable", &token, false)
                .unwrap()
                .is_empty()
        );
        let database = Connection::open(cache.path().join("session-content.sqlite3")).unwrap();
        assert_eq!(
            database
                .query_row("SELECT count(*) FROM files", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            database
                .query_row("SELECT count(*) FROM contents", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(search(
            second.path(),
            cache.path(),
            std::slice::from_ref(&retained),
            "searchable",
            &token,
            false
        )
        .unwrap()
        .contains(&retained));
    }

    #[test]
    fn oversized_record_resumes_at_next_record_and_compressed_pages_match() {
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let path = sessions.join("bounded.jsonl");
        write_records(
            &path,
            &[
                json!({"type":"event_msg","payload":{"type":"user_message","message":"x".repeat(MAX_RECORD)}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","message":"tail is still available"}}),
            ],
        );
        let page = content(root.path(), &path, 0, 20, "large-fixture").unwrap();
        assert!(page.truncated);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].text, "tail is still available");
        let compressed = sessions.join("bounded.jsonl.zst");
        std::fs::write(
            &compressed,
            zstd::stream::encode_all(std::fs::File::open(path).unwrap(), 1).unwrap(),
        )
        .unwrap();
        let compressed_page =
            content(root.path(), &compressed, 0, 20, "compressed-fixture").unwrap();
        assert!(compressed_page.truncated);
        assert_eq!(compressed_page.entries[0].text, page.entries[0].text);
    }

    #[cfg(unix)]
    #[test]
    fn full_text_cannot_cache_a_symlink_outside_the_session_directory() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let outside = root.path().join("private.jsonl");
        std::fs::write(&outside, "private").unwrap();
        let link = sessions.join("linked.jsonl");
        std::os::unix::fs::symlink(outside, &link).unwrap();
        assert!(search(
            root.path(),
            &root.path().join("cache"),
            &[link],
            "private",
            &AtomicBool::new(false),
            false
        )
        .is_err());
    }
}
