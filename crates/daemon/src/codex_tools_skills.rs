use super::{check_cancelled, cli, digest, read_json, write_json};
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use walkdir::WalkDir;

const RECEIPT: &str = ".companion-skill.json";
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRepository {
    pub id: String,
    pub url: String,
    pub branch: Option<String>,
    pub skills: Vec<SkillEntry>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: String,
    pub repository: Option<String>,
    pub managed: bool,
    pub modified: bool,
}
#[derive(Serialize, Deserialize)]
struct Receipt {
    repository: String,
    path: String,
    files: BTreeMap<String, String>,
}

fn repositories_path(data: &Path) -> PathBuf {
    data.join("codex-tools/skill-repositories.json")
}
fn repositories(data: &Path) -> Result<Vec<SkillRepository>> {
    match fs::read(repositories_path(data)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(error) => Err(error.into()),
    }
}
fn repository_root(data: &Path, id: &str) -> Result<PathBuf> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("无效仓库 ID");
    }
    Ok(data.join("codex-tools/repositories").join(id))
}
fn token_path(data: &Path) -> PathBuf {
    data.join("private/codex-tools-hosts.json")
}
pub(super) fn token_hosts(data: &Path) -> Result<Vec<String>> {
    let tokens = tokens(data)?;
    Ok(tokens.keys().cloned().collect())
}
fn tokens(data: &Path) -> Result<BTreeMap<String, String>> {
    match fs::read(token_path(data)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}
fn lock(data: &Path) -> Result<fs::File> {
    fs::create_dir_all(data.join("codex-tools"))?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("codex-tools/.skills.lock"))?;
    lock.lock()?;
    Ok(lock)
}
pub(super) fn set_token(data: &Path, host: &str, token: Option<String>) -> Result<Value> {
    let host = host.trim().to_ascii_lowercase();
    let parsed = url::Url::parse(&format!("https://{host}"))?;
    if parsed.host_str() != Some(host.as_str()) || parsed.path() != "/" {
        bail!("请输入主机名，不含路径、端口或协议");
    }
    let _guard = lock(data)?;
    let mut values = tokens(data)?;
    match token.filter(|token| !token.is_empty()) {
        Some(token) => {
            if token.contains(['\n', '\r', '\0']) {
                bail!("令牌包含无效字符");
            }
            values.insert(host, token);
        }
        None => {
            values.remove(&host);
        }
    }
    write_json(&token_path(data), &values)?;
    Ok(json!({"tokenHosts":values.keys().collect::<Vec<_>>()}))
}

fn normalized_url(input: &str) -> Result<url::Url> {
    let input = input.trim();
    let input = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://github.com/{input}")
    };
    let url = url::Url::parse(&input)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("仓库必须是 HTTPS Git URL（或 GitHub owner/repo），不允许内嵌令牌");
    }
    if url
        .path_segments()
        .map(|segments| segments.filter(|part| !part.is_empty()).count())
        .unwrap_or(0)
        < 2
    {
        bail!("请提供完整仓库地址");
    }
    Ok(url)
}

fn checkout(
    data: &Path,
    repository: &SkillRepository,
    cancelled: &AtomicBool,
) -> Result<(tempfile::TempDir, Vec<SkillEntry>)> {
    let url = normalized_url(&repository.url)?;
    let parent = data.join("codex-tools/repositories");
    fs::create_dir_all(&parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".checkout-")
        .tempdir_in(parent)?;
    let mut command = Command::new("git");
    command.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "http.followRedirects=false",
        "clone",
        "--depth=1",
        "--no-recurse-submodules",
    ]);
    if let Some(branch) = &repository.branch {
        if branch.is_empty() || branch.starts_with('-') || branch.contains(['\0', '\n', '\r']) {
            bail!("分支名称无效");
        }
        command.arg("--branch").arg(branch);
    }
    command
        .arg("--")
        .arg(url.as_str())
        .arg(staging.path().join("repo"));
    command.env("GIT_TERMINAL_PROMPT", "0");
    let token = tokens(data)?.remove(url.host_str().context("仓库无主机")?);
    if let Some(token) = &token {
        // Scope credentials to exactly this HTTPS origin and keep them out of argv and .git/config.
        let origin = url.origin().ascii_serialization();
        let credential =
            base64::engine::general_purpose::STANDARD.encode(format!("oauth2:{token}"));
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{origin}/.extraHeader"))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {credential}"),
            );
    }
    if let Err(error) = cli::run(command, cancelled, 300) {
        let mut message = format!("{error:#}");
        if let Some(token) = token {
            let credential =
                base64::engine::general_purpose::STANDARD.encode(format!("oauth2:{token}"));
            message = message
                .replace(&token, "[redacted]")
                .replace(&credential, "[redacted]");
        }
        bail!("仓库获取失败：{message}");
    }
    let discovered = discover(&staging.path().join("repo"), Some(&repository.id), false)?;
    Ok((staging, discovered))
}

pub(super) fn add_repository(
    data: &Path,
    url: &str,
    branch: Option<String>,
    cancelled: &AtomicBool,
) -> Result<Value> {
    let url = normalized_url(url)?.to_string();
    let _guard = lock(data)?;
    let mut list = repositories(data)?;
    if list
        .iter()
        .any(|repo| repo.url == url && repo.branch == branch)
    {
        bail!("仓库已添加，请点击刷新");
    }
    let mut repo = SkillRepository {
        id: digest(format!("{url}\n{}", branch.as_deref().unwrap_or("")).as_bytes()),
        url,
        branch,
        skills: vec![],
    };
    let (staging, discovered) = checkout(data, &repo, cancelled)?;
    check_cancelled(cancelled)?;
    let target = repository_root(data, &repo.id)?;
    if target.exists() {
        bail!("仓库缓存已存在，请先检查或移除旧缓存");
    }
    fs::rename(staging.path().join("repo"), &target)?;
    repo.skills = discovered;
    list.push(repo.clone());
    if let Err(error) = write_json(&repositories_path(data), &list) {
        let _ = fs::remove_dir_all(target);
        return Err(error);
    }
    Ok(serde_json::to_value(repo)?)
}

fn refresh_locked(
    data: &Path,
    list: &mut [SkillRepository],
    id: &str,
    cancelled: &AtomicBool,
) -> Result<Value> {
    let repo = list
        .iter_mut()
        .find(|repo| repo.id == id)
        .context("仓库不存在")?;
    let (staging, discovered) = checkout(data, repo, cancelled)?;
    check_cancelled(cancelled)?;
    let target = repository_root(data, id)?;
    let backup = staging.path().join("previous");
    if target.exists() {
        fs::rename(&target, &backup)?;
    }
    if let Err(error) = fs::rename(staging.path().join("repo"), &target) {
        if backup.exists() {
            if let Err(rollback) = fs::rename(&backup, &target) {
                let recovery = staging.keep();
                bail!(
                    "仓库替换失败：{error}；回滚失败：{rollback}。旧副本保留在 {}",
                    recovery.display()
                );
            }
        }
        return Err(error.into());
    }
    let old = repo.skills.clone();
    repo.skills = discovered;
    let result = serde_json::to_value(&*repo)?;
    if let Err(error) = write_json(&repositories_path(data), &list) {
        let _ = fs::remove_dir_all(&target);
        if backup.exists() {
            if let Err(rollback) = fs::rename(&backup, &target) {
                let recovery = staging.keep();
                bail!(
                    "仓库索引写入失败：{error}；回滚失败：{rollback}。旧副本保留在 {}",
                    recovery.display()
                );
            }
        }
        list.iter_mut().find(|repo| repo.id == id).unwrap().skills = old;
        return Err(error);
    }
    Ok(result)
}
pub(super) fn refresh_repository(data: &Path, id: &str, cancelled: &AtomicBool) -> Result<Value> {
    let _guard = lock(data)?;
    refresh_locked(data, &mut repositories(data)?, id, cancelled)
}
pub(super) fn remove_repository(data: &Path, id: &str) -> Result<Value> {
    let _guard = lock(data)?;
    let mut list = repositories(data)?;
    list.retain(|repo| repo.id != id);
    write_json(&repositories_path(data), &list)?;
    let root = repository_root(data, id)?;
    if root.exists() {
        fs::remove_dir_all(root)?;
    }
    Ok(json!({"message":"仓库已移除，已安装的 Skills 保留"}))
}

fn metadata(root: &Path) -> Result<(String, String)> {
    let path = root.join("SKILL.md");
    if fs::symlink_metadata(&path)?.file_type().is_symlink()
        || fs::metadata(&path)?.len() > 1024 * 1024
    {
        bail!("SKILL.md 不允许链接或超过 1 MiB");
    }
    let text = fs::read_to_string(path)?;
    let mut name = root
        .file_name()
        .context("技能目录无名称")?
        .to_string_lossy()
        .to_string();
    let mut description = String::new();
    if text.starts_with("---") {
        for line in text.lines().skip(1).take_while(|line| *line != "---") {
            if let Some(value) = line.strip_prefix("name:") {
                name = value.trim().trim_matches(['\'', '"']).to_string();
            }
            if let Some(value) = line.strip_prefix("description:") {
                description = value.trim().trim_matches(['\'', '"']).to_string();
            }
        }
    }
    safe_name(&name)?;
    Ok((name, description))
}
fn safe_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 160
        || name.starts_with('.')
        || name
            .chars()
            .any(|ch| !(ch.is_alphanumeric() || matches!(ch, '-' | '_')))
    {
        bail!("Skill 名称只能包含字母、数字、连字符、下划线");
    }
    Ok(())
}
fn safe_relative(path: &str) -> Result<&Path> {
    let path = Path::new(path);
    if path == Path::new(".") {
        return Ok(path);
    }
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("Skill 路径必须是仓库内相对路径");
    }
    Ok(path)
}
fn discover(root: &Path, repository: Option<&str>, installed: bool) -> Result<Vec<SkillEntry>> {
    if !root.exists() {
        return Ok(vec![]);
    }
    let mut results = Vec::new();
    for entry in WalkDir::new(root)
        .max_depth(12)
        .into_iter()
        .filter_entry(|entry| {
            entry.file_name() != ".git"
                && !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".companion-")
        })
    {
        let entry = entry?;
        if entry.file_name() != "SKILL.md" || !entry.file_type().is_file() {
            continue;
        }
        let folder = entry.path().parent().context("Skill 路径无父目录")?;
        if installed && folder.parent() != Some(root) {
            continue;
        }
        let (name, description) = match metadata(folder) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let receipt = read_json(&folder.join(RECEIPT))
            .ok()
            .and_then(|value| serde_json::from_value::<Receipt>(value).ok());
        let modified = receipt.as_ref().is_some_and(|receipt| {
            manifest(folder)
                .map(|current| current != receipt.files)
                .unwrap_or(true)
        });
        let relative = folder.strip_prefix(root)?;
        let path = if relative.as_os_str().is_empty() {
            ".".to_string()
        } else {
            relative.to_string_lossy().replace('\\', "/")
        };
        results.push(SkillEntry {
            name,
            description,
            path,
            repository: receipt
                .as_ref()
                .map(|receipt| receipt.repository.clone())
                .or_else(|| repository.map(str::to_owned)),
            managed: receipt.is_some(),
            modified,
        });
    }
    results.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(results)
}
pub(super) fn snapshot(
    data: &Path,
    home: &Path,
) -> Result<(Vec<SkillRepository>, Vec<SkillEntry>)> {
    let mut installed = discover(&home.join("skills"), None, true)?;
    // New Codex versions also discover the shared ~/.agents/skills directory.
    // Show those entries, but do not claim ownership of another installer's files.
    if home.file_name().is_some_and(|name| name == ".codex") {
        if let Some(parent) = home.parent() {
            let shared = parent.join(".agents/skills");
            for mut skill in discover(&shared, None, true)? {
                skill.path = shared.join(&skill.path).to_string_lossy().into_owned();
                skill.managed = false;
                installed.push(skill);
            }
        }
    }
    Ok((repositories(data)?, installed))
}

fn manifest(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut bytes = 0;
    for entry in WalkDir::new(root)
        .max_depth(32)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".git")
    {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            bail!("Skill 包含符号链接，未安装");
        }
        if entry.file_type().is_dir() {
            continue;
        }
        if !entry.file_type().is_file() {
            bail!("Skill 包含特殊文件");
        }
        let path = entry.path().strip_prefix(root)?;
        if path == Path::new(RECEIPT) {
            continue;
        }
        bytes += entry.metadata()?.len();
        if bytes > 128 * 1024 * 1024 || files.len() >= 10000 {
            bail!("Skill 超过 128 MiB 或 10000 个文件");
        }
        let content = fs::read(entry.path())?;
        let mut hash = digest(&content);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            hash.push_str(&format!(
                ":{:o}",
                entry.metadata()?.permissions().mode() & 0o111
            ));
        }
        files.insert(path.to_string_lossy().replace('\\', "/"), hash);
    }
    Ok(files)
}

fn install_locked(
    data: &Path,
    home: &Path,
    repository: &str,
    relative: &str,
    replace: bool,
    cancelled: &AtomicBool,
) -> Result<Value> {
    let repos = repositories(data)?;
    let repo = repos
        .iter()
        .find(|repo| repo.id == repository)
        .context("技能仓库不存在")?;
    if !repo.skills.iter().any(|skill| skill.path == relative) {
        bail!("请先刷新仓库并选择已发现的 Skill");
    }
    let root = repository_root(data, repository)?.canonicalize()?;
    let source = root.join(safe_relative(relative)?);
    if !source.canonicalize()?.starts_with(&root) {
        bail!("Skill 路径超出仓库");
    }
    let (name, _) = metadata(&source)?;
    let files = manifest(&source)?;
    let parent = home.join("skills");
    fs::create_dir_all(&parent)?;
    let target = parent.join(&name);
    if target.exists() {
        if !replace {
            bail!("同名 Skill 已存在，未覆盖");
        }
        let receipt: Receipt = serde_json::from_value(
            read_json(&target.join(RECEIPT)).context("此 Skill 不是 Companion 管理，未覆盖")?,
        )?;
        if receipt.repository != repository
            || receipt.path != relative
            || manifest(&target)? != receipt.files
        {
            bail!("Skill 有本地修改或来源变化，已保护原文件；请先备份并处理修改");
        }
    } else if replace {
        bail!("Skill 已被移除，请重新安装");
    }
    let staging = tempfile::Builder::new()
        .prefix(".companion-install-")
        .tempdir_in(&parent)?;
    let next = staging.path().join("next");
    fs::create_dir(&next)?;
    for path in files.keys() {
        check_cancelled(cancelled)?;
        let destination = next.join(safe_relative(path)?);
        fs::create_dir_all(destination.parent().context("文件无父目录")?)?;
        fs::copy(source.join(path), &destination)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(source.join(path))?.permissions().mode() & 0o777;
            fs::set_permissions(&destination, fs::Permissions::from_mode(mode))?;
        }
    }
    // Receipt travels with the skill directory, so installed bytes and provenance commit together.
    write_json(
        &next.join(RECEIPT),
        &Receipt {
            repository: repository.into(),
            path: relative.into(),
            files,
        },
    )?;
    check_cancelled(cancelled)?;
    let backup = staging.path().join("previous");
    if target.exists() {
        fs::rename(&target, &backup)?;
    }
    if let Err(error) = fs::rename(&next, &target) {
        if backup.exists() {
            if let Err(rollback) = fs::rename(&backup, &target) {
                let recovery = staging.keep();
                bail!(
                    "安装失败：{error}；回滚失败：{rollback}。旧副本已保留在 {}",
                    recovery.display()
                );
            }
        }
        return Err(error.into());
    }
    Ok(json!({"message":format!("{name} 已安装"), "name":name}))
}
pub(super) fn install(
    data: &Path,
    home: &Path,
    repository: &str,
    relative: &str,
    cancelled: &AtomicBool,
) -> Result<Value> {
    let _guard = lock(data)?;
    install_locked(data, home, repository, relative, false, cancelled)
}
pub(super) fn update(
    data: &Path,
    home: &Path,
    name: &str,
    cancelled: &AtomicBool,
) -> Result<Value> {
    safe_name(name)?;
    let _guard = lock(data)?;
    let target = home.join("skills").join(name);
    let receipt: Receipt = serde_json::from_value(
        read_json(&target.join(RECEIPT)).context("此 Skill 未受管理，不能自动更新")?,
    )?;
    if manifest(&target)? != receipt.files {
        bail!("Skill 含本地修改，已保护原文件");
    }
    refresh_locked(
        data,
        &mut repositories(data)?,
        &receipt.repository,
        cancelled,
    )?;
    install_locked(
        data,
        home,
        &receipt.repository,
        &receipt.path,
        true,
        cancelled,
    )
}
pub(super) fn remove(data: &Path, home: &Path, name: &str) -> Result<Value> {
    safe_name(name)?;
    let _guard = lock(data)?;
    let parent = home.join("skills");
    let target = parent.join(name);
    let receipt: Receipt = serde_json::from_value(
        read_json(&target.join(RECEIPT)).context("此 Skill 未受管理，不能自动删除")?,
    )?;
    if manifest(&target)? != receipt.files {
        bail!("Skill 含本地修改，已保护原文件；请先备份并处理修改");
    }
    let trash = tempfile::Builder::new()
        .prefix(".companion-remove-")
        .tempdir_in(&parent)?;
    fs::rename(&target, trash.path().join("removed"))?;
    Ok(json!({"message":format!("{name} 已卸载")}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(data: &Path) -> (String, PathBuf) {
        let id = digest(b"fixture");
        let root = repository_root(data, &id).unwrap();
        fs::create_dir_all(root.join("skills/sample")).unwrap();
        fs::write(
            root.join("skills/sample/SKILL.md"),
            "---\nname: sample\ndescription: example\n---\nInstructions",
        )
        .unwrap();
        let repo = SkillRepository {
            id: id.clone(),
            url: "https://example.test/owner/repo".into(),
            branch: None,
            skills: discover(&root, Some(&id), false).unwrap(),
        };
        write_json(&repositories_path(data), &vec![repo]).unwrap();
        (id, root)
    }
    #[test]
    fn protects_user_edits_and_never_overwrites_unmanaged_skills() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (id, _) = fixture(data.path());
        install(
            data.path(),
            home.path(),
            &id,
            "skills/sample",
            &AtomicBool::new(false),
        )
        .unwrap();
        fs::write(home.path().join("skills/sample/user.txt"), "my changes").unwrap();
        assert!(remove(data.path(), home.path(), "sample")
            .unwrap_err()
            .to_string()
            .contains("本地修改"));
        assert!(install(
            data.path(),
            home.path(),
            &id,
            "skills/sample",
            &AtomicBool::new(false)
        )
        .is_err());
        assert_eq!(
            fs::read_to_string(home.path().join("skills/sample/user.txt")).unwrap(),
            "my changes"
        );
    }
    #[test]
    fn accepts_git_hosts_without_assuming_github_and_rejects_path_escape() {
        for host in [
            "github.com",
            "gitlab.com",
            "gitea.example.com",
            "forgejo.example.com",
        ] {
            assert!(normalized_url(&format!("https://{host}/owner/repo")).is_ok());
        }
        assert!(normalized_url("https://token@example.com/a/b").is_err());
        assert!(safe_relative("../outside").is_err());
        assert!(safe_name("../x").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn symlink_cannot_escape_install_and_tokens_are_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (id, root) = fixture(data.path());
        symlink("/etc/passwd", root.join("skills/sample/escape")).unwrap();
        assert!(install(
            data.path(),
            home.path(),
            &id,
            "skills/sample",
            &AtomicBool::new(false)
        )
        .is_err());
        set_token(data.path(), "gitlab.example.com", Some("secret".into())).unwrap();
        assert_eq!(token_hosts(data.path()).unwrap(), ["gitlab.example.com"]);
        assert_eq!(
            fs::metadata(token_path(data.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    #[test]
    fn cancellation_leaves_original_install_unchanged() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (id, _) = fixture(data.path());
        assert!(install(
            data.path(),
            home.path(),
            &id,
            "skills/sample",
            &AtomicBool::new(true)
        )
        .is_err());
        assert!(!home.path().join("skills/sample").exists());
    }
    #[test]
    fn discovery_lists_over_ninety_external_skills_without_claiming_ownership() {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        for index in 0..100 {
            let name = format!("fixture-{index}");
            let path = home.path().join("skills").join(&name);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: local fixture\n---\nBody\n"),
            )
            .unwrap();
        }
        let result = set_token(
            data.path(),
            "gitlab.example.com",
            Some("fixture-private-token".into()),
        )
        .unwrap();
        assert!(!result.to_string().contains("fixture-private-token"));
        let (repositories, installed) = snapshot(data.path(), home.path()).unwrap();
        assert!(repositories.is_empty());
        assert_eq!(installed.len(), 100);
        assert!(installed.iter().all(|entry| !entry.managed));
        assert!(!serde_json::to_string(&installed)
            .unwrap()
            .contains("fixture-private-token"));
    }
}
