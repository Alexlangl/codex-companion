use crate::error::{CompanionError, Result};
use std::env;
use std::path::PathBuf;

pub fn default_data_dir() -> Result<PathBuf> {
    if let Some(path) = env_path("CODEX_COMPANION_HOME") {
        return Ok(path);
    }
    let home = dirs::home_dir().ok_or(CompanionError::HomeDirUnavailable)?;
    Ok(home.join(".codex-companion"))
}

pub fn default_config_path() -> Result<PathBuf> {
    Ok(default_data_dir()?.join("config.json"))
}

/// Shared by independent Companion stores for the same OS user.
pub fn account_coordination_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".codex-companion-coordination")
}

pub fn default_codex_dir() -> Result<PathBuf> {
    if let Some(path) = env_path("CODEX_COMPANION_CODEX_DIR") {
        return Ok(path);
    }
    // ConfigStore::default only depends on Companion's data root, not CODEX_HOME.
    let preferences = crate::runtime_preferences::read(&crate::ConfigStore::default()?)?;
    let home = dirs::home_dir().ok_or(CompanionError::HomeDirUnavailable)?;
    Ok(resolve_codex_dir(
        None,
        preferences.codex_dir,
        env_path("CODEX_HOME"),
        home,
    ))
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn resolve_codex_dir(
    companion: Option<PathBuf>,
    saved: Option<PathBuf>,
    native: Option<PathBuf>,
    home: PathBuf,
) -> PathBuf {
    companion
        .or(saved)
        .or(native)
        .unwrap_or_else(|| home.join(".codex"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_directory_precedence_is_explicit_without_mutating_environment() {
        let root = PathBuf::from("/fixture");
        assert_eq!(
            resolve_codex_dir(
                Some(root.join("override")),
                Some(root.join("saved")),
                Some(root.join("native")),
                root.clone()
            ),
            root.join("override")
        );
        assert_eq!(
            resolve_codex_dir(
                None,
                Some(root.join("saved")),
                Some(root.join("native")),
                root.clone()
            ),
            root.join("saved")
        );
        assert_eq!(
            resolve_codex_dir(None, None, Some(root.join("native")), root.clone()),
            root.join("native")
        );
        assert_eq!(
            resolve_codex_dir(None, None, None, root.clone()),
            root.join(".codex")
        );
    }
}
