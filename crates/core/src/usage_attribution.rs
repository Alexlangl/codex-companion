//! Minimal billing provenance, independent of disposable request/diagnostic logs.
//! No prompts, response text, headers or credentials are retained.
use crate::{CompanionError, Result, TokenUsageEvent};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

fn db_error(error: rusqlite::Error) -> CompanionError {
    CompanionError::InvalidConfig(format!("用量来源数据库: {error}"))
}

fn metadata_db(data_dir: &Path) -> Result<Connection> {
    std::fs::create_dir_all(data_dir).map_err(|error| CompanionError::io(data_dir, error))?;
    let db = Connection::open(data_dir.join("usage-attribution.sqlite3")).map_err(db_error)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(db_error)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS request_billing_metadata (
        request_id TEXT NOT NULL, provider_id TEXT NOT NULL, cost_multiplier TEXT NOT NULL,
        first_response_ms INTEGER, latency_ms INTEGER, PRIMARY KEY(request_id,provider_id));",
    )
    .map_err(db_error)?;
    Ok(db)
}

/// Capture the billing multiplier before each provider attempt; retries cannot rewrite it.
/// No request payload, response body, credentials or user text is retained.
pub fn record_request_billing_start(
    data_dir: &Path,
    request_id: &str,
    provider_id: &str,
) -> Result<()> {
    if request_id.is_empty() || provider_id.is_empty() {
        return Ok(());
    }
    let pricing_path = data_dir.join("model-pricing.json");
    let multiplier = match std::fs::read(&pricing_path) {
        Ok(bytes) => {
            let settings: Value = serde_json::from_slice(&bytes)
                .map_err(|error| CompanionError::json(&pricing_path, error))?;
            let value = settings
                .get("providerMultipliers")
                .or_else(|| settings.get("provider_multipliers"))
                .and_then(Value::as_object)
                .and_then(|values| {
                    values
                        .iter()
                        .find(|(key, _)| key.trim().eq_ignore_ascii_case(provider_id.trim()))
                        .map(|(_, value)| value)
                });
            match value {
                Some(Value::String(value)) => value.clone(),
                Some(Value::Number(value)) => value.to_string(),
                None => "1".into(),
                _ => return Err(CompanionError::InvalidConfig("账号成本倍率无效".into())),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "1".into(),
        Err(error) => return Err(CompanionError::io(&pricing_path, error)),
    };
    if !multiplier
        .parse::<f64>()
        .ok()
        .is_some_and(|value| value.is_finite() && value > 0.)
    {
        return Err(CompanionError::InvalidConfig(
            "账号成本倍率必须是正数".into(),
        ));
    }
    metadata_db(data_dir)?.execute("INSERT OR IGNORE INTO request_billing_metadata(request_id,provider_id,cost_multiplier) VALUES (?1,?2,?3)",params![request_id,provider_id,multiplier]).map_err(db_error)?;
    Ok(())
}

/// Attach observed timings only to an attempt with a start-time billing snapshot.
pub fn record_request_billing_finish(
    data_dir: &Path,
    request_id: &str,
    provider_id: &str,
    first_response_ms: Option<u64>,
    latency_ms: Option<u64>,
) -> Result<()> {
    let safe = |value: Option<u64>| value.and_then(|v| i64::try_from(v).ok());
    metadata_db(data_dir)?.execute("UPDATE request_billing_metadata SET first_response_ms=COALESCE(first_response_ms,?3),latency_ms=COALESCE(latency_ms,?4) WHERE request_id=?1 AND provider_id=?2",params![request_id,provider_id,safe(first_response_ms),safe(latency_ms)]).map_err(db_error)?;
    Ok(())
}

#[derive(Clone)]
struct BillingMatch {
    completed: i64,
    provider: String,
    request: String,
    multiplier: Option<String>,
    first_response_ms: Option<u64>,
    latency_ms: Option<u64>,
}

/// Record only an actual terminal Responses result, after protocol conversion.
pub fn record_usage_attribution(
    data_dir: &Path,
    request_id: &str,
    session_id: &str,
    provider_id: &str,
    value: &Value,
) -> Result<()> {
    let kind = value.get("type").and_then(Value::as_str);
    if kind.is_some() && !matches!(kind, Some("response.completed" | "response.incomplete")) {
        return Ok(());
    }
    let response = value.get("response").unwrap_or(value);
    if !matches!(
        response.get("status").and_then(Value::as_str),
        Some("completed" | "incomplete")
    ) {
        return Ok(());
    }
    let Some(usage) = response.get("usage") else {
        return Ok(());
    };
    let (Some(input), Some(output)) = (
        usage.get("input_tokens").and_then(Value::as_u64),
        usage.get("output_tokens").and_then(Value::as_u64),
    ) else {
        return Ok(());
    };
    let cached = usage
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input);
    if session_id.is_empty()
        || session_id.len() > 256
        || provider_id.is_empty()
        || input > i64::MAX as u64
        || output > i64::MAX as u64
    {
        return Ok(());
    }
    std::fs::create_dir_all(data_dir).map_err(|source| CompanionError::io(data_dir, source))?;
    let db = Connection::open(data_dir.join("usage-attribution.sqlite3")).map_err(db_error)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(db_error)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS usage_attribution (
        request_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, provider_id TEXT NOT NULL,
        input_tokens INTEGER NOT NULL, cached_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
        completed_at INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS usage_attribution_session ON usage_attribution(session_id, completed_at);").map_err(db_error)?;
    db.execute(
        "INSERT OR IGNORE INTO usage_attribution VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            request_id,
            session_id,
            provider_id,
            input as i64,
            cached as i64,
            output as i64,
            Utc::now().timestamp_millis()
        ],
    )
    .map_err(db_error)?;
    Ok(())
}

/// Match an event's session, full input/cached/output counters and completion time.
/// Ambiguous matches and pre-upgrade history remain unassigned; never use current routing.
pub fn apply_usage_attribution(data_dir: &Path, events: &mut [TokenUsageEvent]) -> Result<()> {
    let path = data_dir.join("usage-attribution.sqlite3");
    if !path.exists() {
        return Ok(());
    }
    let db =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_error)?;
    db.busy_timeout(Duration::from_secs(2)).map_err(db_error)?;
    let mut grouped = BTreeMap::<String, Vec<usize>>::new();
    let has_usage:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_attribution')",[],|row|row.get(0)).map_err(db_error)?;
    if !has_usage {
        return Ok(());
    }
    for (index, event) in events.iter().enumerate() {
        if let Some(session) = &event.session_id {
            grouped.entry(session.clone()).or_default().push(index);
        }
    }
    let metadata_exists:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='request_billing_metadata')",[],|row|row.get(0)).map_err(db_error)?;
    let sql = if metadata_exists {
        "SELECT u.provider_id,u.input_tokens,u.cached_tokens,u.output_tokens,u.completed_at,u.request_id,m.cost_multiplier,m.first_response_ms,m.latency_ms FROM usage_attribution u LEFT JOIN request_billing_metadata m ON m.request_id=u.request_id AND m.provider_id=u.provider_id WHERE u.session_id=?1"
    } else {
        "SELECT provider_id,input_tokens,cached_tokens,output_tokens,completed_at,request_id,NULL,NULL,NULL FROM usage_attribution WHERE session_id=?1"
    };
    let mut stmt = db.prepare(sql).map_err(db_error)?;
    for (session, indices) in grouped {
        let rows = stmt
            .query_map([session], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<u64>>(7)?,
                    row.get::<_, Option<u64>>(8)?,
                ))
            })
            .map_err(db_error)?;
        let mut matches = BTreeMap::<(u64, u64, u64), Vec<BillingMatch>>::new();
        for row in rows {
            let (
                provider,
                input,
                cached,
                output,
                completed,
                request,
                multiplier,
                first_response_ms,
                latency_ms,
            ) = row.map_err(db_error)?;
            matches
                .entry((input, cached, output))
                .or_default()
                .push(BillingMatch {
                    completed,
                    provider,
                    request,
                    multiplier,
                    first_response_ms,
                    latency_ms,
                });
        }
        for index in indices {
            let event = &mut events[index];
            let Some(time) = event
                .timestamp
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| t.timestamp_millis())
            else {
                continue;
            };
            let input = event
                .input_tokens
                .saturating_add(event.cached_input_tokens)
                .saturating_add(event.cache_write_input_tokens);
            let Some(candidates) =
                matches.get(&(input, event.cached_input_tokens, event.output_tokens))
            else {
                continue;
            };
            let eligible: Vec<_> = candidates
                .iter()
                .filter(|entry| (-2_000..=30_000).contains(&time.saturating_sub(entry.completed)))
                .collect();
            let providers: BTreeSet<_> = eligible.iter().map(|entry| &entry.provider).collect();
            if providers.len() == 1 {
                event.provider_id = providers.first().map(|p| (*p).clone());
            }
            // Identical counters may occur twice in a turn. Never pick a random request.
            if let [matched] = eligible.as_slice() {
                event.request_id = Some(matched.request.clone());
                event.cost_multiplier = matched.multiplier.clone();
                event.first_response_ms = matched.first_response_ms;
                event.latency_ms = matched.latency_ms;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn request_snapshot_freezes_multiplier_and_timings_without_ambiguous_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("model-pricing.json"),
            json!({"providerMultipliers":{"p":"0.25"}}).to_string(),
        )
        .unwrap();
        record_request_billing_start(dir.path(), "r", "p").unwrap();
        // A running request has metadata but no completed-usage table yet.
        apply_usage_attribution(dir.path(), &mut []).unwrap();
        std::fs::write(
            dir.path().join("model-pricing.json"),
            json!({"providerMultipliers":{"p":"2.0"}}).to_string(),
        )
        .unwrap();
        record_request_billing_start(dir.path(), "r", "p").unwrap();
        record_request_billing_finish(dir.path(), "r", "p", Some(1000), Some(5000)).unwrap();
        let result = json!({"status":"completed","usage":{"input_tokens":100,"output_tokens":20}});
        record_usage_attribution(dir.path(), "r", "s", "p", &result).unwrap();
        let event = TokenUsageEvent {
            session_id: Some("s".into()),
            timestamp: Some(Utc::now().to_rfc3339()),
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        };
        let mut events = vec![event.clone()];
        apply_usage_attribution(dir.path(), &mut events).unwrap();
        assert_eq!(events[0].cost_multiplier.as_deref(), Some("0.25"));
        assert_eq!(events[0].first_response_ms, Some(1000));
        assert_eq!(events[0].latency_ms, Some(5000));
        assert_eq!(events[0].request_id.as_deref(), Some("r"));
        record_request_billing_start(dir.path(), "r2", "p").unwrap();
        record_usage_attribution(dir.path(), "r2", "s", "p", &result).unwrap();
        let mut events = vec![event];
        apply_usage_attribution(dir.path(), &mut events).unwrap();
        assert_eq!(events[0].provider_id.as_deref(), Some("p"));
        assert!(events[0].cost_multiplier.is_none());
        assert!(events[0].request_id.is_none());
    }
    #[test]
    fn matches_actual_provider_with_exact_counters_and_rejects_ambiguous_or_old_usage() {
        let dir = tempfile::tempdir().unwrap();
        let result = json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":80}}}});
        record_usage_attribution(dir.path(), "req-a", "s1", "provider-a", &result).unwrap();
        // Idempotent delivery cannot overwrite the original provider.
        record_usage_attribution(dir.path(), "req-a", "s1", "provider-b", &result).unwrap();
        let event = TokenUsageEvent {
            session_id: Some("s1".into()),
            timestamp: Some(Utc::now().to_rfc3339()),
            provider_id: Some("codex-companion".into()),
            input_tokens: 20,
            cached_input_tokens: 80,
            output_tokens: 20,
            ..Default::default()
        };
        let mut events = vec![
            event.clone(),
            TokenUsageEvent {
                session_id: Some("other".into()),
                ..event.clone()
            },
            TokenUsageEvent {
                timestamp: Some("2020-01-01T00:00:00Z".into()),
                ..event.clone()
            },
            TokenUsageEvent {
                output_tokens: 21,
                ..event.clone()
            },
        ];
        apply_usage_attribution(dir.path(), &mut events).unwrap();
        assert_eq!(events[0].provider_id.as_deref(), Some("provider-a"));
        assert!(events[1..]
            .iter()
            .all(|e| e.provider_id.as_deref() == Some("codex-companion")));
        record_usage_attribution(dir.path(), "req-b", "s1", "provider-b", &result).unwrap();
        let mut events = vec![event];
        apply_usage_attribution(dir.path(), &mut events).unwrap();
        assert_eq!(events[0].provider_id.as_deref(), Some("codex-companion"));
    }
    #[test]
    fn failed_or_missing_usage_creates_no_provenance() {
        let dir = tempfile::tempdir().unwrap();
        for value in [
            json!({"type":"response.failed"}),
            json!({"status":"completed"}),
        ] {
            record_usage_attribution(dir.path(), "r", "s", "p", &value).unwrap();
        }
        assert!(!dir.path().join("usage-attribution.sqlite3").exists());
    }
}
