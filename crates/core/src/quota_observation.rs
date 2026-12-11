//! Account allowances are server observations, never estimates from token usage.
use crate::{
    CompanionError, ConfigStore, ProviderAccountInfo, ProviderConfig, ProviderKind,
    ProviderQuotaWindow, Result,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct QuotaObservation {
    pub pool: String,
    pub windows: Vec<ProviderQuotaWindow>,
}

fn window(
    label: &str,
    used: f64,
    minutes: Option<i64>,
    reset: Option<i64>,
) -> Option<ProviderQuotaWindow> {
    if !used.is_finite() || !(0.0..=100.0).contains(&used) {
        return None;
    }
    Some(ProviderQuotaWindow {
        label: label.into(),
        remaining_percent: 100.0 - used,
        window_minutes: minutes.filter(|v| *v > 0),
        reset_at: reset
            .and_then(|v| DateTime::<Utc>::from_timestamp(v, 0))
            .map(|v| v.to_rfc3339()),
    })
}

impl QuotaObservation {
    pub fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        let read = |name: &str| headers.get(name)?.to_str().ok();
        let mut windows = Vec::new();
        for (prefix, label) in [("primary", "5h"), ("secondary", "Week")] {
            if let Some(value) = read(&format!("x-codex-{prefix}-used-percent"))
                .and_then(|v| v.parse().ok())
                .and_then(|used| {
                    window(
                        label,
                        used,
                        read(&format!("x-codex-{prefix}-window-minutes"))
                            .and_then(|v| v.parse().ok()),
                        read(&format!("x-codex-{prefix}-reset-at")).and_then(|v| v.parse().ok()),
                    )
                })
            {
                windows.push(value);
            }
        }
        (!windows.is_empty()).then_some(Self {
            pool: "codex".into(),
            windows,
        })
    }

    pub fn from_event(event: &Value) -> Option<Self> {
        if !matches!(
            event["type"].as_str(),
            Some("codex.rate_limits" | "rate_limits.updated")
        ) {
            return None;
        }
        let pool = event
            .get("metered_limit_name")
            .filter(|v| !v.is_null())
            .or_else(|| event.get("limit_name").filter(|v| !v.is_null()))
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .trim();
        if pool.is_empty() || pool.len() > 128 {
            return None;
        }
        let mut windows = Vec::new();
        for (key, label) in [("primary", "5h"), ("secondary", "Week")] {
            let value = &event["rate_limits"][key];
            if let Some(value) = value["used_percent"].as_f64().and_then(|used| {
                window(
                    label,
                    used,
                    value["window_minutes"].as_i64(),
                    value["reset_at"].as_i64(),
                )
            }) {
                windows.push(value);
            }
        }
        (!windows.is_empty()).then_some(Self {
            pool: pool.to_lowercase(),
            windows,
        })
    }
}

fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|v| v.with_timezone(&Utc))
}

/// Within a known reset window, a delayed response cannot increase remaining quota.
fn reconcile(old: &ProviderQuotaWindow, new: &mut ProviderQuotaWindow) -> bool {
    let previous = old.reset_at.as_deref().and_then(timestamp);
    let next = new.reset_at.as_deref().and_then(timestamp);
    if previous.zip(next).is_some_and(|(old, new)| new < old) {
        return false;
    }
    if previous.is_some() && previous == next && old.window_minutes == new.window_minutes {
        new.remaining_percent = new.remaining_percent.min(old.remaining_percent);
    }
    true
}

pub fn merge_observation(
    account: &mut ProviderAccountInfo,
    observation: &QuotaObservation,
    at: DateTime<Utc>,
) {
    let ordinary = observation.pool == "codex";
    let target = if ordinary {
        &mut account.quota_windows
    } else {
        account
            .model_quota_windows
            .entry(observation.pool.clone())
            .or_default()
    };
    for incoming in &observation.windows {
        let key = format!("{}:{}", observation.pool, incoming.label);
        if account
            .quota_updated_at
            .get(&key)
            .and_then(|v| timestamp(v))
            .is_some_and(|v| v > at)
        {
            continue;
        }
        let mut value = incoming.clone();
        if let Some(previous) = target.iter_mut().find(|w| w.label == value.label) {
            if !reconcile(previous, &mut value) {
                continue;
            }
            *previous = value;
        } else {
            target.push(value);
        }
        account.quota_updated_at.insert(key, at.to_rfc3339());
        if ordinary {
            if incoming.label == "5h" {
                account.quota_hourly_present = Some(true);
            }
            if incoming.label == "Week" {
                account.quota_weekly_present = Some(true);
            }
        }
    }
    if ordinary {
        if let Some(lowest) = account
            .quota_windows
            .iter()
            .min_by(|a, b| a.remaining_percent.total_cmp(&b.remaining_percent))
        {
            account.quota_label = Some(lowest.label.clone());
            account.quota_percent = Some(lowest.remaining_percent);
            account.quota_reset_at = lowest.reset_at.clone();
        }
    }
}

/// Merge a polling result with live observations without marking untouched windows fresh.
pub fn reconcile_polled_account(
    previous: &ProviderAccountInfo,
    incoming: &mut ProviderAccountInfo,
) {
    let at = incoming
        .last_refresh_at
        .as_deref()
        .and_then(timestamp)
        .unwrap_or_else(Utc::now);
    // /wham/usage refreshes ordinary windows. Model pools on its account value
    // were cloned before the request and are not new server observations.
    incoming.model_quota_windows = previous.model_quota_windows.clone();
    incoming.quota_updated_at = previous.quota_updated_at.clone();
    let observed = QuotaObservation {
        pool: "codex".into(),
        windows: incoming.quota_windows.clone(),
    };
    incoming.quota_windows = previous.quota_windows.clone();
    // Preserve legacy per-account timestamps for untouched windows before the
    // polling result advances last_refresh_at for account/profile metadata.
    for value in &previous.quota_windows {
        let key = format!("codex:{}", value.label);
        if !incoming.quota_updated_at.contains_key(&key) {
            if let Some(at) = previous.last_refresh_at.as_deref().and_then(timestamp) {
                incoming.quota_updated_at.insert(key, at.to_rfc3339());
            } else if !observed.windows.iter().any(|v| v.label == value.label) {
                incoming.quota_windows.retain(|v| v.label != value.label);
            }
        }
    }
    for (label, old_present, present) in [
        (
            "5h",
            previous.quota_hourly_present,
            &mut incoming.quota_hourly_present,
        ),
        (
            "Week",
            previous.quota_weekly_present,
            &mut incoming.quota_weekly_present,
        ),
    ] {
        let newer_live = previous
            .quota_updated_at
            .get(&format!("codex:{label}"))
            .and_then(|s| timestamp(s))
            .is_some_and(|observed| observed > at);
        if newer_live {
            *present = old_present;
        } else if !observed.windows.iter().any(|v| v.label == label) {
            if *present == Some(false) {
                incoming.quota_windows.retain(|v| v.label != label);
            } else {
                *present = old_present;
            }
        }
    }
    merge_observation(incoming, &observed, at);
    if incoming.quota_windows.is_empty() {
        incoming.quota_label = None;
        incoming.quota_percent = None;
        incoming.quota_reset_at = None;
    }
}

/// Capture against the provider identity at request start; a replaced account must not receive old quota.
pub fn record_observation(
    store: &ConfigStore,
    provider: &ProviderConfig,
    observation: &QuotaObservation,
) -> Result<()> {
    if provider.kind != ProviderKind::OfficialCodex {
        return Ok(());
    }
    let now = Utc::now();
    let account = store.update(|config| {
        let Some(current) = config.providers.get_mut(&provider.id) else {
            return Ok(None);
        };
        let identity = |p: &ProviderConfig| {
            p.account
                .as_ref()
                .map(|a| (a.account_id.clone(), a.user_id.clone()))
        };
        if current.kind != provider.kind
            || current.base_url != provider.base_url
            || current.auth_ref != provider.auth_ref
            || identity(current) != identity(provider)
        {
            return Ok(None);
        }
        let account = current.account.get_or_insert_with(Default::default);
        merge_observation(account, observation, now);
        Ok(Some(account.clone()))
    })?;
    if let Some(account) = account {
        record_history(&store.data_dir(), &provider.id, &account, now)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaHistoryPoint {
    pub provider_id: String,
    pub pool: String,
    pub label: String,
    pub observed_at: String,
    pub remaining_percent: f64,
    pub reset_at: Option<String>,
    pub window_minutes: Option<i64>,
}

fn db_error(error: rusqlite::Error) -> CompanionError {
    CompanionError::InvalidConfig(format!("配额历史: {error}"))
}
fn open_history(dir: &Path) -> Result<Connection> {
    std::fs::create_dir_all(dir).map_err(|e| CompanionError::io(dir, e))?;
    let path = dir.join("quota-history.sqlite3");
    let db = Connection::open(&path).map_err(db_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CompanionError::io(&path, e))?;
    }
    db.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(db_error)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS quota_history (
        provider TEXT, pool TEXT, label TEXT, minute INTEGER, at TEXT, remaining REAL, reset_at TEXT, window_minutes INTEGER,
        PRIMARY KEY(provider,pool,label,minute));
        CREATE INDEX IF NOT EXISTS quota_history_time ON quota_history(minute);").map_err(db_error)?;
    Ok(db)
}

pub fn record_history(
    dir: &Path,
    provider: &str,
    account: &ProviderAccountInfo,
    now: DateTime<Utc>,
) -> Result<()> {
    if account.quota_windows.is_empty() && account.model_quota_windows.is_empty() {
        return Ok(());
    }
    let mut db = open_history(dir)?;
    let tx = db.transaction().map_err(db_error)?;
    for (pool, windows) in std::iter::once(("codex", &account.quota_windows)).chain(
        account
            .model_quota_windows
            .iter()
            .map(|(pool, windows)| (pool.as_str(), windows)),
    ) {
        for value in windows {
            let at = account
                .quota_updated_at
                .get(&format!("{pool}:{}", value.label))
                .or(account.last_refresh_at.as_ref());
            let Some(at) = at.and_then(|s| timestamp(s)) else {
                continue;
            };
            tx.execute("INSERT INTO quota_history VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                ON CONFLICT(provider,pool,label,minute) DO UPDATE SET at=excluded.at,remaining=excluded.remaining,reset_at=excluded.reset_at,window_minutes=excluded.window_minutes",
                params![provider,pool,value.label,at.timestamp()/60,at.to_rfc3339(),value.remaining_percent,value.reset_at,value.window_minutes]).map_err(db_error)?;
        }
    }
    tx.execute(
        "DELETE FROM quota_history WHERE minute < ?1",
        [now.timestamp() / 60 - 90 * 24 * 60],
    )
    .map_err(db_error)?;
    tx.commit().map_err(db_error)
}

pub fn history(
    store: &ConfigStore,
    provider: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Vec<QuotaHistoryPoint>> {
    let parse = |s: Option<&str>| -> Result<Option<i64>> {
        s.map(|s| {
            timestamp(s)
                .map(|v| v.timestamp() / 60)
                .ok_or_else(|| CompanionError::InvalidConfig("配额历史时间必须是 RFC3339".into()))
        })
        .transpose()
    };
    let from = parse(from)?;
    let to = parse(to)?;
    if !store.data_dir().join("quota-history.sqlite3").exists() {
        return Ok(Vec::new());
    }
    let db = open_history(&store.data_dir())?;
    let mut stmt = db.prepare("SELECT provider,pool,label,at,remaining,reset_at,window_minutes FROM quota_history
        WHERE (?1 IS NULL OR provider=?1) AND (?2 IS NULL OR minute>=?2) AND (?3 IS NULL OR minute<=?3)
        ORDER BY minute DESC LIMIT 10000").map_err(db_error)?;
    let rows = stmt
        .query_map(params![provider, from, to], |r| {
            Ok(QuotaHistoryPoint {
                provider_id: r.get(0)?,
                pool: r.get(1)?,
                label: r.get(2)?,
                observed_at: r.get(3)?,
                remaining_percent: r.get(4)?,
                reset_at: r.get(5)?,
                window_minutes: r.get(6)?,
            })
        })
        .map_err(db_error)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn header_observations_do_not_refresh_missing_windows_or_old_accounts() {
        let temp = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(temp.path().join("config.json"));
        let provider: ProviderConfig = serde_json::from_value(json!({"id":"p","name":"p","kind":"official_codex","baseUrl":"https://chatgpt.com/backend-api/codex","modelMap":{},"priority":0,"enabled":true,"account":{"accountId":"original"}})).unwrap();
        store
            .update(|config| {
                config
                    .providers
                    .insert(provider.id.clone(), provider.clone());
                Ok(())
            })
            .unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-codex-primary-used-percent", "40".parse().unwrap());
        headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        headers.insert("x-codex-primary-reset-at", "2000000000".parse().unwrap());
        let observation = QuotaObservation::from_headers(&headers).unwrap();
        record_observation(&store, &provider, &observation).unwrap();
        let account = store.load().unwrap().providers["p"]
            .account
            .clone()
            .unwrap();
        assert_eq!(account.quota_windows[0].remaining_percent, 60.0);
        assert!(account.quota_updated_at.contains_key("codex:5h"));
        assert!(!account.quota_updated_at.contains_key("codex:Week"));
        assert_eq!(history(&store, Some("p"), None, None).unwrap().len(), 1);
        store
            .update(|config| {
                config.providers.get_mut("p").unwrap().account = Some(ProviderAccountInfo {
                    account_id: Some("replacement".into()),
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();
        record_observation(&store, &provider, &observation).unwrap();
        assert!(store.load().unwrap().providers["p"]
            .account
            .as_ref()
            .unwrap()
            .quota_windows
            .is_empty());
    }

    #[test]
    fn polling_preserves_separate_live_pools_and_monotonic_same_reset() {
        let now = Utc::now();
        let mut previous = ProviderAccountInfo::default();
        for (pool, used) in [("codex", 60), ("gpt-6.2-astra", 90)] {
            let observation = QuotaObservation::from_event(&json!({"type":"codex.rate_limits","metered_limit_name":pool,"rate_limits":{"primary":{"used_percent":used,"window_minutes":300,"reset_at":2000000000}}})).unwrap();
            merge_observation(&mut previous, &observation, now);
        }
        let mut incoming = ProviderAccountInfo {
            quota_windows: vec![ProviderQuotaWindow {
                label: "5h".into(),
                remaining_percent: 80.0,
                window_minutes: Some(300),
                reset_at: Some(
                    DateTime::from_timestamp(2000000000, 0)
                        .unwrap()
                        .to_rfc3339(),
                ),
            }],
            last_refresh_at: Some((now + chrono::Duration::seconds(1)).to_rfc3339()),
            ..Default::default()
        };
        reconcile_polled_account(&previous, &mut incoming);
        assert_eq!(incoming.quota_windows[0].remaining_percent, 40.0);
        assert_eq!(
            incoming.model_quota_windows["gpt-6.2-astra"][0].remaining_percent,
            10.0
        );
        assert_eq!(
            incoming.quota_updated_at["gpt-6.2-astra:5h"],
            now.to_rfc3339()
        );
        assert!(!incoming.quota_updated_at.contains_key("codex:Week"));
    }
    #[test]
    fn polling_does_not_rejuvenate_copied_model_pools_or_missing_legacy_windows() {
        let old = Utc::now() - chrono::Duration::minutes(10);
        let mut previous = ProviderAccountInfo {
            last_refresh_at: Some(old.to_rfc3339()),
            quota_weekly_present: Some(true),
            quota_windows: vec![ProviderQuotaWindow {
                label: "Week".into(),
                remaining_percent: 70.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let model = QuotaObservation::from_event(&json!({"type":"codex.rate_limits","metered_limit_name":"gpt-6.2-astra","rate_limits":{"primary":{"used_percent":100}}})).unwrap();
        merge_observation(&mut previous, &model, old);
        let mut incoming = previous.clone();
        incoming.last_refresh_at = Some(Utc::now().to_rfc3339());
        incoming.quota_windows = vec![ProviderQuotaWindow {
            label: "5h".into(),
            remaining_percent: 80.0,
            ..Default::default()
        }];
        reconcile_polled_account(&previous, &mut incoming);
        assert_eq!(incoming.quota_updated_at["codex:Week"], old.to_rfc3339());
        assert_eq!(
            incoming.quota_updated_at["gpt-6.2-astra:5h"],
            old.to_rfc3339()
        );
        assert_eq!(incoming.model_quota_windows, previous.model_quota_windows);
        assert_eq!(
            incoming
                .quota_windows
                .iter()
                .find(|v| v.label == "Week")
                .unwrap()
                .remaining_percent,
            70.0
        );
    }

    #[test]
    fn older_poll_without_reset_cannot_overwrite_a_newer_live_observation() {
        let now = Utc::now();
        let mut previous = ProviderAccountInfo::default();
        let live = QuotaObservation::from_event(
            &json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":60}}}),
        )
        .unwrap();
        merge_observation(&mut previous, &live, now);
        let mut incoming = ProviderAccountInfo {
            last_refresh_at: Some((now - chrono::Duration::seconds(1)).to_rfc3339()),
            quota_windows: vec![ProviderQuotaWindow {
                label: "5h".into(),
                remaining_percent: 80.0,
                ..Default::default()
            }],
            quota_hourly_present: Some(false),
            ..Default::default()
        };
        reconcile_polled_account(&previous, &mut incoming);
        assert_eq!(incoming.quota_windows[0].remaining_percent, 40.0);
        assert_eq!(incoming.quota_hourly_present, Some(true));
        assert_eq!(incoming.quota_updated_at["codex:5h"], now.to_rfc3339());
    }

    #[test]
    fn delayed_same_window_cannot_restore_quota_but_next_reset_can() {
        let mut account = ProviderAccountInfo::default();
        let at = Utc::now();
        for (used, reset, expected) in [
            (60, 2000000000, 40.0),
            (30, 2000000000, 40.0),
            (5, 2000000300, 95.0),
            (90, 2000000000, 95.0),
        ] {
            let observation = QuotaObservation::from_event(&json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":used,"window_minutes":300,"reset_at":reset}}})).unwrap();
            merge_observation(&mut account, &observation, at);
            assert_eq!(account.quota_windows[0].remaining_percent, expected);
        }
        assert_eq!(account.quota_weekly_present, None);
        assert!(!account.quota_updated_at.contains_key("codex:Week"));
    }
    #[test]
    fn model_pool_is_separate_and_invalid_values_do_not_overwrite() {
        let mut account = ProviderAccountInfo::default();
        let observation = QuotaObservation::from_event(&json!({"type":"codex.rate_limits","metered_limit_name":"gpt-6.2-astra","rate_limits":{"primary":{"used_percent":80}}})).unwrap();
        merge_observation(&mut account, &observation, Utc::now());
        assert!(account.quota_windows.is_empty());
        assert_eq!(
            account.model_quota_windows["gpt-6.2-astra"][0].remaining_percent,
            20.0
        );
        assert!(QuotaObservation::from_event(
            &json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":101}}})
        )
        .is_none());
    }
}
