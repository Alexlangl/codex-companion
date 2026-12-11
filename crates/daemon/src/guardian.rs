//! Modify local Guardian budget switches only after the installed official
//! executable confirms both the precise failure and the proposed repair.
use codex_companion_core::{atomic_write_private_file, CompanionError, Result};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use toml_edit::{DocumentMut, Item};
#[derive(PartialEq, Eq)]
enum Validation {
    Valid,
    BudgetMismatch,
    Unavailable,
}
fn classify(success: bool, bytes: &[u8]) -> Validation {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return Validation::Unavailable;
    };
    if success
        && value.get("appServerVersion").is_some_and(Value::is_string)
        && value
            .get("configRequirements")
            .is_some_and(Value::is_object)
    {
        return Validation::Valid;
    }
    let detail = value
        .pointer("/error/data/detail")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mismatch = detail
        .strip_prefix("elastic section minimums must sum to DEFAULT_MAX_INPUT_TOKENS (")
        .and_then(|v| v.split_once("), got "))
        .is_some_and(
            |(a, b)| matches!((a.parse::<u64>(),b.parse::<u64>()),(Ok(a),Ok(b)) if a != b),
        );
    if !success
        && value.pointer("/error/data/reason").and_then(Value::as_str) == Some("configLoad")
        && mismatch
    {
        Validation::BudgetMismatch
    } else {
        Validation::Unavailable
    }
}
pub(crate) fn repair(codex_dir: &Path, environment: &[(String, String)]) -> Result<bool> {
    let path = codex_dir.join("config.toml");
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
        return Ok(false);
    }
    let original = fs::read_to_string(&path).map_err(|e| CompanionError::io(&path, e))?;
    let doc = original
        .parse::<DocumentMut>()
        .map_err(|e| CompanionError::InvalidConfig(e.to_string()))?;
    let keys: Vec<&str> = [
        ("sync_elastic_budgeting", "sync_elastic_sections"),
        ("async_elastic_budgeting", "async_elastic_sections"),
    ]
    .into_iter()
    .filter(|(key, sections)| {
        doc.get("features")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("guardianv2"))
            .and_then(Item::as_table_like)
            .is_some_and(|t| {
                t.get(key).and_then(Item::as_bool) == Some(true)
                    && t.get(sections)
                        .and_then(Item::as_table_like)
                        .is_some_and(|t| !t.is_empty())
            })
    })
    .map(|(key, _)| key)
    .collect();
    if keys.is_empty() {
        return Ok(false);
    }
    let executable = [
        "/Applications/ChatGPT.app/Contents/Resources/codex",
        "/Applications/Codex.app/Contents/Resources/codex",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .unwrap_or("codex");
    let deadline = Instant::now() + Duration::from_secs(4);
    let validate = |disabled: &[&str]| {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return Validation::Unavailable;
        };
        let mut command = Command::new(executable);
        command
            .args(["app-server", "--print-startup-config"])
            .env("CODEX_HOME", codex_dir)
            .current_dir(codex_dir)
            .envs(environment.iter().cloned());
        for key in disabled {
            command
                .arg("-c")
                .arg(format!("features.guardianv2.{key}=false"));
        }
        crate::process_io::run(&mut command, vec![], timeout)
            .map(|o| classify(o.success, &o.stdout))
            .unwrap_or(Validation::Unavailable)
    };
    repair_validated(&path, &original, doc, &keys, validate)
}
fn repair_validated(
    path: &Path,
    original: &str,
    mut doc: DocumentMut,
    keys: &[&str],
    mut validate: impl FnMut(&[&str]) -> Validation,
) -> Result<bool> {
    if validate(&[]) != Validation::BudgetMismatch {
        return Ok(false);
    }
    let mut candidates: Vec<Vec<&str>> = keys.iter().map(|key| vec![*key]).collect();
    if keys.len() > 1 {
        candidates.push(keys.to_vec());
    }
    let Some(selected) = candidates
        .into_iter()
        .find(|keys| validate(keys) == Validation::Valid)
    else {
        return Ok(false);
    };
    for key in selected {
        doc["features"]["guardianv2"][key] = toml_edit::value(false);
    }
    let repaired = doc.to_string();
    if fs::read_to_string(path).ok().as_deref() != Some(original) {
        return Ok(false);
    }
    // Preserve an owner-only copy for review/rollback, never replace unrelated keys.
    atomic_write_private_file(
        &path.with_extension("toml.guardian-backup"),
        original.as_bytes(),
    )?;
    atomic_write_private_file(path, repaired.as_bytes())?;
    if validate(&[]) == Validation::Valid {
        return Ok(true);
    }
    if fs::read_to_string(path).ok().as_deref() == Some(repaired.as_str()) {
        atomic_write_private_file(path, original.as_bytes())?;
    }
    Ok(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrelated_errors_never_trigger_repair() {
        assert!(
            classify(
                false,
                br#"{"error":{"data":{"reason":"configLoad","detail":"invalid review group"}}}"#
            ) == Validation::Unavailable
        );
    }
    #[test]
    fn validated_budget_repair_preserves_review_and_groups_and_rolls_back_failure() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let text="approval_policy = 'on-request'\n[features.guardianv2]\nsync_elastic_budgeting=true\n[features.guardianv2.sync_elastic_sections]\nuser_group=100\n";
        fs::write(&path, text).unwrap();
        let mut n = 0;
        assert!(repair_validated(
            &path,
            text,
            text.parse().unwrap(),
            &["sync_elastic_budgeting"],
            |_| {
                n += 1;
                if n == 1 {
                    Validation::BudgetMismatch
                } else {
                    Validation::Valid
                }
            }
        )
        .unwrap());
        let fixed = fs::read_to_string(&path).unwrap();
        assert!(fixed.contains("approval_policy = 'on-request'"));
        assert!(fixed.contains("user_group=100"));
        assert_eq!(
            fixed.parse::<DocumentMut>().unwrap()["features"]["guardianv2"]
                ["sync_elastic_budgeting"]
                .as_bool(),
            Some(false)
        );
        fs::write(&path, text).unwrap();
        let mut n = 0;
        assert!(!repair_validated(
            &path,
            text,
            text.parse().unwrap(),
            &["sync_elastic_budgeting"],
            |_| {
                n += 1;
                if n == 1 {
                    Validation::BudgetMismatch
                } else if n == 2 {
                    Validation::Valid
                } else {
                    Validation::Unavailable
                }
            }
        )
        .unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}
