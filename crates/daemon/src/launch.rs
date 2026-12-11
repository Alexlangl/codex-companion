use crate::models::discover_relay_model_slugs_with_store;
use crate::runtime::CompanionDaemon;
use codex_companion_core::{
    default_codex_dir, provider_direct_auth_ref, provider_endpoint_is_chat_completions,
    provider_relay_auth_ref, CliLaunchOutcome, CliLaunchRequest, CodexInstallStatus,
    CodexLaunchMode, CodexLaunchOutcome, CompanionConfig, CompanionError, GroupPolicy,
    ProviderConfig, ProviderGroup, ProviderKind, ProviderLaunchMode, RelayConfig, RepairOptions,
    RepairOutcome, RepairPlan, Result, TerminalKind, COMPANION_PROVIDER_ID,
};
use codex_companion_provider::{
    provider_uses_agent_identity, provider_uses_codex_oauth, selected_providers_for_group,
};
use codex_companion_state::{
    companion_model_catalog_path, doctor, install_companion_provider_for_relay,
    install_direct_provider_with_options, official_codex_auth_is_resolvable,
    official_codex_oauth_is_resolvable, repair_state_for_launch, CodexInstallSnapshot,
    CodexOfficialAuthStatus, DirectInstallOptions,
};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

const SINGLE_PROVIDER_GROUP_PREFIX: &str = "single-";
pub(crate) const CODEX_OPENAI_PROVIDER_ID: &str = "openai";
const CHATGPT_APP_NAME: &str = "ChatGPT";
const LEGACY_CODEX_APP_NAME: &str = "Codex";
const CODEX_CLIENT_DISPLAY_NAME: &str = "ChatGPT / Codex";

impl CompanionDaemon {
    pub fn preview_cli_command(&self, request: &CliLaunchRequest) -> Result<String> {
        let mut request = request.clone();
        request.working_directory = resolve_working_directory(&request)?;
        let home = request
            .codex_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(default_codex_dir)?;
        resolved_cli_shell_command(&request, &home)
    }

    pub fn launch_cli(&self, mut request: CliLaunchRequest) -> Result<CliLaunchOutcome> {
        request.working_directory = resolve_working_directory(&request)?;
        let terminal = resolve_terminal(request.terminal.clone());
        let home = request
            .codex_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(default_codex_dir)?;
        let command = resolved_cli_shell_command(&request, &home)?;
        let config = self.store.load()?;
        let mut environment = config
            .app
            .last_codex_target_provider_id
            .as_deref()
            .map(|id| {
                codex_companion_core::runtime_preferences::provider_desktop_environment(
                    &self.store,
                    id,
                )
            })
            .transpose()?
            .unwrap_or_default();
        environment.push(("CODEX_HOME".into(), home.to_string_lossy().into_owned()));
        let script = private_cli_script(&self.store.data_dir(), &command, &environment, &terminal)?;
        let launched = launch_cli_terminal(&terminal, &request.working_directory, &script.command);
        if !launched {
            let _ = fs::remove_file(&script.path);
        }
        self.store.update(|config| {
            config.app.preferred_terminal = terminal.clone();
            config
                .app
                .recent_working_directories
                .retain(|path| path != &request.working_directory);
            config
                .app
                .recent_working_directories
                .insert(0, request.working_directory.clone());
            config.app.recent_working_directories.truncate(8);
            Ok(())
        })?;
        Ok(CliLaunchOutcome {
            command,
            terminal,
            working_directory: request.working_directory,
            launched,
            message: if launched {
                "已在所选终端启动 Codex CLI".to_string()
            } else {
                "终端启动失败，命令已生成，可复制后手动执行".to_string()
            },
        })
    }

    pub fn launch_group(
        &self,
        group_id: &str,
        codex_dir: Option<PathBuf>,
    ) -> Result<CodexLaunchOutcome> {
        let previous_config = self.store.load()?;
        let previous_launch_mode = previous_config.app.last_codex_launch_mode.clone();
        let pending_relay_restart = previous_config.app.codex_restart_required_on_next_relay;
        let group = previous_config
            .groups
            .get(group_id)
            .cloned()
            .ok_or_else(|| CompanionError::InvalidConfig(format!("unknown group: {group_id}")))?;
        let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
        let relay_installed = doctor(codex_dir.clone(), &previous_config.relay)?.installed;
        let restart_required = relay_restart_required(
            relay_installed,
            previous_launch_mode.as_ref(),
            pending_relay_restart,
        );
        let selected = selected_providers_for_group(&previous_config, &group);
        let token_source = group_relay_token_source(&group, &selected);
        let models = relay_model_slugs_with_discovery(
            &self.store,
            &selected,
            &previous_config.relay.account_protection,
        );
        let official_auth_provider = relay_official_auth_provider(&previous_config, &selected);
        let mut launch_environment =
            codex_companion_core::runtime_preferences::provider_desktop_environment(
                &self.store,
                official_auth_provider
                    .as_ref()
                    .map(|p| p.id.as_str())
                    .unwrap_or(""),
            )?;
        launch_environment.push((
            "CODEX_HOME".into(),
            codex_dir.to_string_lossy().into_owned(),
        ));
        let relay_install = install_relay_for_launch(
            &codex_dir,
            &previous_config.relay,
            &token_source,
            &models,
            official_auth_provider.as_ref(),
            previous_config.app.preserve_official_codex_auth,
        )?;
        let RelayInstallOutcome {
            mut codex,
            install_snapshot,
            client_restart_required,
        } = relay_install;
        let model_settings = match codex_companion_state::apply_codex_settings(
            &self.store,
            &codex_dir,
            selected.first().map(|p| p.id.as_str()),
        ) {
            Ok(report) => report,
            Err(error) => return Err(rollback_launch_install(install_snapshot, error)),
        };
        append_model_settings_warnings(&mut codex, &model_settings);
        if let Err(error) =
            self.commit_group_relay_launch(group_id, &previous_config.relay.base_url())
        {
            return Err(rollback_launch_install(install_snapshot, error));
        }
        let restart_required = restart_required
            || launch_proxy_changed(&self.store, &launch_environment)
            || client_restart_required
            || model_settings.restart_required
            || repair_preview_requires_client_restart(
                &codex_dir,
                COMPANION_PROVIDER_ID.to_string(),
            );
        stop_codex_before_repair(restart_required);
        let repair = repair_for_launch(
            &codex_dir,
            COMPANION_PROVIDER_ID.to_string(),
            &launch_environment,
        );
        let restart_required = restart_required || repair_requires_client_restart(&repair);
        let codex_launch =
            ensure_codex_started_with_environment(restart_required, launch_environment.clone());
        record_launch_proxy(&self.store, &launch_environment, codex_launch);

        Ok(CodexLaunchOutcome {
            mode: CodexLaunchMode::GroupRelay,
            target_id: group.id.clone(),
            target_provider_id: COMPANION_PROVIDER_ID.to_string(),
            message: with_codex_status(
                relay_launch_message("分组", &group.name, restart_required, codex_launch),
                &codex.message,
            ),
            repair,
            restart_required,
            codex_started: codex_launch.codex_started(),
            codex,
        })
    }

    pub fn launch_provider(
        &self,
        provider_id: &str,
        codex_dir: Option<PathBuf>,
    ) -> Result<CodexLaunchOutcome> {
        self.launch_provider_with_mode(provider_id, codex_dir, ProviderLaunchMode::Auto)
    }

    pub fn launch_provider_with_mode(
        &self,
        provider_id: &str,
        codex_dir: Option<PathBuf>,
        mode: ProviderLaunchMode,
    ) -> Result<CodexLaunchOutcome> {
        let config_snapshot = self.store.load()?;
        let previous_launch_mode = config_snapshot.app.last_codex_launch_mode.clone();
        let pending_relay_restart = config_snapshot.app.codex_restart_required_on_next_relay;
        let provider = config_snapshot
            .providers
            .get(provider_id)
            .cloned()
            .ok_or_else(|| {
                CompanionError::InvalidConfig(format!("unknown provider: {provider_id}"))
            })?;
        let codex_dir = codex_dir.unwrap_or(default_codex_dir()?);
        // Agent Identity requires Companion's runtime signer. OAuth and PAT
        // accounts can use Codex's native direct path and must not be silently
        // coerced back to the local relay.
        let mode =
            if matches!(mode, ProviderLaunchMode::Direct) && provider_requires_relay(&provider) {
                ProviderLaunchMode::Relay
            } else {
                mode
            };

        let should_direct = match mode {
            ProviderLaunchMode::Direct => {
                if !provider_can_direct_connect(&provider) {
                    if provider_endpoint_is_chat_completions(&provider.base_url) {
                        return Err(CompanionError::InvalidConfig(format!(
                            "provider {} 只提供 Chat Completions 接口；ChatGPT / Codex 直连发送 Responses 请求，必须改用本地代理完成协议转换",
                            provider.name
                        )));
                    }
                    return Err(CompanionError::InvalidConfig(format!(
                        "provider {} 缺少直连所需的账号材料、API Key 文件或环境变量",
                        provider.name
                    )));
                }
                true
            }
            ProviderLaunchMode::Relay => false,
            ProviderLaunchMode::Auto => {
                !provider_auto_prefers_relay(&provider) && provider_can_direct_connect(&provider)
            }
        };

        let mut launch_environment =
            codex_companion_core::runtime_preferences::provider_desktop_environment(
                &self.store,
                &provider.id,
            )?;
        launch_environment.push((
            "CODEX_HOME".into(),
            codex_dir.to_string_lossy().into_owned(),
        ));
        if should_direct {
            let install_snapshot = CodexInstallSnapshot::capture(&codex_dir)?;
            let client_target = CodexLaunchTarget::from_env();
            let manage_client = manages_client_for_codex_dir(&codex_dir);
            let client_was_running =
                manage_client && !client_target.skip_restart && codex_running(&client_target);
            if client_was_running {
                stop_codex_and_wait(&client_target);
            }
            let mut codex = match install_direct_provider_with_options(
                Some(codex_dir.clone()),
                &provider,
                DirectInstallOptions {
                    preserve_official_codex_auth: config_snapshot.app.preserve_official_codex_auth,
                },
            ) {
                Ok(codex) => codex,
                Err(error) => {
                    restart_client_after_direct_failure(&client_target, client_was_running);
                    return Err(error);
                }
            };
            let model_settings = match codex_companion_state::apply_codex_settings(
                &self.store,
                &codex_dir,
                Some(&provider.id),
            ) {
                Ok(report) => report,
                Err(error) => {
                    let error = rollback_launch_install(install_snapshot, error);
                    restart_client_after_direct_failure(&client_target, client_was_running);
                    return Err(error);
                }
            };
            append_model_settings_warnings(&mut codex, &model_settings);
            if let Err(error) = self.commit_direct_provider_launch(
                &provider,
                config_snapshot.app.preserve_official_codex_auth,
            ) {
                let error = rollback_launch_install(install_snapshot, error);
                restart_client_after_direct_failure(&client_target, client_was_running);
                return Err(error);
            }
            let target_provider_id = direct_repair_target_provider_id(&provider);
            let repair =
                repair_for_launch(&codex_dir, target_provider_id.clone(), &launch_environment);
            let restart_required = true;
            // Let the config/auth writes settle before launching the desktop
            // client. The old process is already gone, so it cannot write its
            // stale in-memory settings back over the direct provider.
            thread::sleep(Duration::from_millis(750));
            let codex_launch = if manage_client {
                ensure_codex_started_with_environment(true, launch_environment.clone())
            } else {
                CodexProcessLaunch::none()
            };
            record_launch_proxy(&self.store, &launch_environment, codex_launch);
            return Ok(CodexLaunchOutcome {
                mode: CodexLaunchMode::ProviderDirect,
                target_id: provider.id.clone(),
                target_provider_id,
                message: with_codex_status(
                    direct_launch_message(&provider.name, codex_launch),
                    &codex.message,
                ),
                repair,
                restart_required,
                codex_started: codex_launch.codex_started(),
                codex,
            });
        }

        let relay_installed = doctor(codex_dir.clone(), &config_snapshot.relay)?.installed;
        let restart_required = relay_restart_required(
            relay_installed,
            previous_launch_mode.as_ref(),
            pending_relay_restart,
        );
        let token_source = provider_relay_token_source(&provider);
        let models = relay_model_slugs_with_discovery(
            &self.store,
            std::slice::from_ref(&provider),
            &config_snapshot.relay.account_protection,
        );
        let selected = std::slice::from_ref(&provider);
        let official_auth_provider = relay_official_auth_provider(&config_snapshot, selected);
        let relay_install = install_relay_for_launch(
            &codex_dir,
            &config_snapshot.relay,
            &token_source,
            &models,
            official_auth_provider.as_ref(),
            config_snapshot.app.preserve_official_codex_auth,
        )?;
        let RelayInstallOutcome {
            mut codex,
            install_snapshot,
            client_restart_required,
        } = relay_install;
        let model_settings = match codex_companion_state::apply_codex_settings(
            &self.store,
            &codex_dir,
            Some(&provider.id),
        ) {
            Ok(report) => report,
            Err(error) => return Err(rollback_launch_install(install_snapshot, error)),
        };
        append_model_settings_warnings(&mut codex, &model_settings);
        if let Err(error) =
            self.commit_provider_relay_launch(&provider.id, &config_snapshot.relay.base_url())
        {
            return Err(rollback_launch_install(install_snapshot, error));
        }
        let restart_required = restart_required
            || launch_proxy_changed(&self.store, &launch_environment)
            || client_restart_required
            || model_settings.restart_required
            || repair_preview_requires_client_restart(
                &codex_dir,
                COMPANION_PROVIDER_ID.to_string(),
            );
        stop_codex_before_repair(restart_required);
        let repair = repair_for_launch(
            &codex_dir,
            COMPANION_PROVIDER_ID.to_string(),
            &launch_environment,
        );
        let restart_required = restart_required || repair_requires_client_restart(&repair);
        let codex_launch =
            ensure_codex_started_with_environment(restart_required, launch_environment.clone());
        record_launch_proxy(&self.store, &launch_environment, codex_launch);

        Ok(CodexLaunchOutcome {
            mode: CodexLaunchMode::ProviderRelay,
            target_id: provider.id.clone(),
            target_provider_id: COMPANION_PROVIDER_ID.to_string(),
            message: with_codex_status(
                format!(
                    "{}，原因：{}",
                    relay_launch_message(
                        "provider",
                        &provider.name,
                        restart_required,
                        codex_launch
                    ),
                    provider_relay_reason(&provider)
                ),
                &codex.message,
            ),
            repair,
            restart_required,
            codex_started: codex_launch.codex_started(),
            codex,
        })
    }

    fn commit_direct_provider_launch(
        &self,
        expected_provider: &ProviderConfig,
        expected_preserve_official_auth: bool,
    ) -> Result<()> {
        self.store.update(|config| {
            let current = config
                .providers
                .get(&expected_provider.id)
                .ok_or_else(|| {
                    CompanionError::InvalidConfig(format!(
                        "unknown provider: {}",
                        expected_provider.id
                    ))
                })?;
            if !same_direct_install_target(current, expected_provider)
                || config.app.preserve_official_codex_auth != expected_preserve_official_auth
            {
                return Err(CompanionError::InvalidConfig(format!(
                    "provider {} 的直连配置在启动过程中发生变化，已取消本次切换以避免 Codex 使用旧配置",
                    expected_provider.id
                )));
            }
            config.app.last_codex_launch_mode = Some(CodexLaunchMode::ProviderDirect);
            config.app.last_codex_target_provider_id = Some(expected_provider.id.clone());
            config.app.codex_restart_required_on_next_relay = false;
            Ok(())
        })
    }

    fn commit_group_relay_launch(
        &self,
        group_id: &str,
        expected_relay_base_url: &str,
    ) -> Result<()> {
        self.store.update(|config| {
            ensure_relay_install_is_current(config, expected_relay_base_url)?;
            if !config.groups.contains_key(group_id) {
                return Err(CompanionError::InvalidConfig(format!(
                    "unknown group: {group_id}"
                )));
            }
            config.relay.active_group_id = group_id.to_string();
            record_relay_launch(config, CodexLaunchMode::GroupRelay);
            Ok(())
        })
    }

    fn commit_provider_relay_launch(
        &self,
        provider_id: &str,
        expected_relay_base_url: &str,
    ) -> Result<ProviderGroup> {
        self.store.update(|config| {
            ensure_relay_install_is_current(config, expected_relay_base_url)?;
            let provider = config.providers.get(provider_id).cloned().ok_or_else(|| {
                CompanionError::InvalidConfig(format!("unknown provider: {provider_id}"))
            })?;
            if config
                .app
                .provider_launch_modes
                .get(provider_id)
                .is_some_and(|mode| matches!(mode, ProviderLaunchMode::Direct))
            {
                config
                    .app
                    .provider_launch_modes
                    .insert(provider_id.to_string(), ProviderLaunchMode::Relay);
            }
            let group = single_provider_group(&provider);
            config.groups.insert(group.id.clone(), group.clone());
            config.relay.active_group_id = group.id.clone();
            record_relay_launch(config, CodexLaunchMode::ProviderRelay);
            Ok(group)
        })
    }
}

fn same_direct_install_target(current: &ProviderConfig, expected: &ProviderConfig) -> bool {
    current.id == expected.id
        && current.name == expected.name
        && current.kind == expected.kind
        && current.base_url == expected.base_url
        && effective_direct_auth_ref(current) == effective_direct_auth_ref(expected)
}

fn effective_direct_auth_ref(provider: &ProviderConfig) -> Option<&str> {
    provider_direct_auth_ref(provider)
}

fn ensure_relay_install_is_current(
    config: &codex_companion_core::CompanionConfig,
    expected_relay_base_url: &str,
) -> Result<()> {
    let current = config.relay.base_url();
    if current == expected_relay_base_url {
        return Ok(());
    }
    Err(CompanionError::InvalidConfig(format!(
        "本地代理地址在启动过程中从 {expected_relay_base_url} 变更为 {current}，已取消本次切换以避免 Codex 连接旧地址"
    )))
}

fn record_relay_launch(config: &mut codex_companion_core::CompanionConfig, mode: CodexLaunchMode) {
    config.app.last_codex_launch_mode = Some(mode);
    config.app.last_codex_target_provider_id = Some(COMPANION_PROVIDER_ID.to_string());
    config.app.codex_restart_required_on_next_relay = false;
}

struct RelayInstallOutcome {
    codex: CodexInstallStatus,
    install_snapshot: CodexInstallSnapshot,
    client_restart_required: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct CodexClientStartupState {
    config: Option<Vec<u8>>,
    auth: Option<Vec<u8>>,
    model_catalog: Option<Vec<u8>>,
}

impl CodexClientStartupState {
    fn capture(codex_dir: &Path) -> Result<Self> {
        Ok(Self {
            config: read_optional_file(&codex_dir.join("config.toml"))?,
            auth: read_optional_file(&codex_dir.join("auth.json"))?,
            model_catalog: read_optional_file(&companion_model_catalog_path(codex_dir))?,
        })
    }
}

fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    if !path.exists() {
        return Ok(None);
    }
    fs::read(path)
        .map(Some)
        .map_err(|source| CompanionError::io(path, source))
}

fn install_relay_for_launch(
    codex_dir: &Path,
    relay: &RelayConfig,
    token_source: &str,
    model_slugs: &[String],
    official_auth_provider: Option<&ProviderConfig>,
    preserve_official_auth: bool,
) -> Result<RelayInstallOutcome> {
    let before = CodexClientStartupState::capture(codex_dir)?;
    let snapshot = CodexInstallSnapshot::capture(codex_dir)?;
    let install_result = (|| -> Result<(CodexInstallStatus, bool)> {
        let outcome = install_companion_provider_for_relay(
            Some(codex_dir.to_path_buf()),
            relay,
            Some(token_source),
            model_slugs,
            official_auth_provider,
            preserve_official_auth,
        )?;
        let mut codex = outcome.codex;
        append_relay_auth_status(
            &mut codex.message,
            &outcome.official_auth,
            outcome.managed_model_catalog,
        );
        let after = CodexClientStartupState::capture(codex_dir)?;
        Ok((codex, before != after))
    })();

    match install_result {
        Ok((codex, client_restart_required)) => Ok(RelayInstallOutcome {
            codex,
            install_snapshot: snapshot,
            client_restart_required,
        }),
        Err(error) => Err(rollback_launch_install(snapshot, error)),
    }
}

fn rollback_launch_install(
    snapshot: CodexInstallSnapshot,
    error: CompanionError,
) -> CompanionError {
    match snapshot.restore() {
        Ok(()) => {
            CompanionError::InvalidConfig(format!("{error}；启动未完成，Codex 配置已自动恢复"))
        }
        Err(rollback_error) => CompanionError::InvalidConfig(format!(
            "{error}；自动恢复 Codex 配置失败: {rollback_error}"
        )),
    }
}

fn validate_working_directory(path: &std::path::Path) -> Result<()> {
    if !path.is_dir() {
        return Err(CompanionError::InvalidConfig(format!(
            "CLI 工作目录不存在或不是目录: {}",
            path.display()
        )));
    }
    Ok(())
}

fn resolve_working_directory(request: &CliLaunchRequest) -> Result<PathBuf> {
    if let Some(path) = std::iter::once(&request.working_directory)
        .chain(request.fallback_working_directories.iter())
        .find(|path| path.is_dir())
    {
        return Ok(path.clone());
    }
    validate_working_directory(&request.working_directory)?;
    Ok(request.working_directory.clone())
}

#[cfg(all(test, not(target_os = "windows")))]
fn cli_shell_command(request: &CliLaunchRequest) -> String {
    cli_shell_command_with_program(request, "codex")
}

#[cfg(not(target_os = "windows"))]
fn cli_shell_command_with_program(request: &CliLaunchRequest, program: &str) -> String {
    let codex_command = request
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|session_id| format!("{program} resume {}", shell_quote(session_id)))
        .unwrap_or_else(|| program.to_string());
    format!(
        "cd {} && {codex_command}",
        shell_quote(&request.working_directory.to_string_lossy())
    )
}

#[cfg(all(test, target_os = "windows"))]
fn cli_shell_command(request: &CliLaunchRequest) -> String {
    cli_shell_command_with_program(request, "codex")
}

#[cfg(target_os = "windows")]
fn cli_shell_command_with_program(request: &CliLaunchRequest, program: &str) -> String {
    let terminal = resolve_terminal(request.terminal.clone());
    let resume_session_id = request
        .resume_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if matches!(terminal, TerminalKind::PowerShell | TerminalKind::Pwsh) {
        let working_directory =
            powershell_single_quote(&request.working_directory.to_string_lossy());
        let codex_command = resume_session_id
            .map(|session_id| format!("{program} resume '{}'", powershell_single_quote(session_id)))
            .unwrap_or_else(|| program.to_string());
        return format!("Set-Location -LiteralPath '{working_directory}'; {codex_command}");
    }
    let working_directory = cmd_quote(&request.working_directory.to_string_lossy());
    let codex_command = resume_session_id
        .map(|session_id| format!("{program} resume {}", cmd_quote(session_id)))
        .unwrap_or_else(|| program.to_string());
    format!("cd /d {working_directory} && {codex_command}")
}

fn resolved_cli_shell_command(request: &CliLaunchRequest, home: &Path) -> Result<String> {
    let installation = crate::codex_tools::resolve_cli(home)
        .map_err(|error| CompanionError::InvalidConfig(format!("查找 Codex CLI 失败: {error}")))?
        .ok_or_else(|| {
            CompanionError::InvalidConfig(
                "没有找到可用 Codex CLI，请在工具管理中安装或检查路径".into(),
            )
        })?;
    let mut arguments = Vec::new();
    if let Some((distribution, linux_home)) = crate::codex_tools::wsl_home(home) {
        arguments.extend([
            "wsl.exe".to_string(),
            "--distribution".into(),
            distribution,
            "--cd".into(),
        ]);
        let working_directory = crate::codex_tools::wsl_home(&request.working_directory)
            .map(|(_, path)| path)
            .unwrap_or_else(|| request.working_directory.to_string_lossy().into_owned());
        arguments.extend([
            working_directory,
            "--exec".into(),
            "env".into(),
            format!("CODEX_HOME={linux_home}"),
            installation.path.to_string_lossy().into_owned(),
        ]);
    } else {
        #[cfg(not(target_os = "windows"))]
        arguments.extend(["env".into(), format!("CODEX_HOME={}", home.display())]);
        arguments.push(installation.path.to_string_lossy().into_owned());
    }
    #[cfg(not(target_os = "windows"))]
    let program = arguments
        .iter()
        .map(|value| shell_quote(value))
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(target_os = "windows")]
    let program = if matches!(
        resolve_terminal(request.terminal.clone()),
        TerminalKind::PowerShell | TerminalKind::Pwsh
    ) {
        format!(
            "& {}",
            arguments
                .iter()
                .map(|value| format!("'{}'", powershell_single_quote(value)))
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        arguments
            .iter()
            .map(|value| cmd_quote(value))
            .collect::<Vec<_>>()
            .join(" ")
    };
    Ok(cli_shell_command_with_program(request, &program))
}

struct PrivateCliScript {
    path: PathBuf,
    command: String,
}

fn private_cli_script(
    data: &Path,
    command: &str,
    environment: &[(String, String)],
    terminal: &TerminalKind,
) -> Result<PrivateCliScript> {
    let directory = data.join("private/cli-launch");
    fs::create_dir_all(&directory).map_err(|error| CompanionError::io(&directory, error))?;
    let temporary = tempfile::Builder::new()
        .prefix("launch-")
        .suffix(if cfg!(windows) { ".ps1" } else { ".sh" })
        .tempfile_in(&directory)
        .map_err(|error| CompanionError::io(&directory, error))?;
    let path = temporary.path().to_path_buf();
    #[cfg(not(target_os = "windows"))]
    let script = {
        let _ = terminal;
        let mut text = format!(
            "#!/bin/sh\nset +x\nrm -f -- {}\n",
            shell_quote(&path.to_string_lossy())
        );
        for (key, value) in environment {
            if !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(CompanionError::InvalidConfig("无效环境变量名称".into()));
            }
            text.push_str(&format!("export {key}={}\n", shell_quote(value)));
        }
        text.push_str(command);
        text.push('\n');
        text
    };
    #[cfg(target_os = "windows")]
    let script = {
        let mut text =
            "Set-PSDebug -Off\nRemove-Item -LiteralPath $PSCommandPath -Force\n".to_string();
        for (key, value) in environment {
            if !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(CompanionError::InvalidConfig("无效环境变量名称".into()));
            }
            text.push_str(&format!(
                "[Environment]::SetEnvironmentVariable('{}', '{}', 'Process')\n",
                powershell_single_quote(key),
                powershell_single_quote(value)
            ));
        }
        let names = environment
            .iter()
            .filter(|(key, _)| key != "CODEX_HOME")
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>()
            .join(":");
        text.push_str(&format!("$env:WSLENV = $env:WSLENV + ':{}'\n", names));
        if matches!(terminal, TerminalKind::PowerShell | TerminalKind::Pwsh) {
            text.push_str(command);
        } else {
            text.push_str(&format!(
                "& cmd.exe /d /s /c '{}'",
                powershell_single_quote(command)
            ));
        }
        text.push('\n');
        text
    };
    codex_companion_core::atomic_write_private_file(&path, script.as_bytes())?;
    // The terminal may start asynchronously. Keep the private script until it executes and deletes itself.
    let (_, path) = temporary
        .keep()
        .map_err(|error| CompanionError::io(&path, error.error))?;
    #[cfg(not(target_os = "windows"))]
    let command = format!("sh {}", shell_quote(&path.to_string_lossy()));
    #[cfg(target_os = "windows")]
    let command = format!(
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -File {}",
        cmd_quote(&path.to_string_lossy())
    );
    Ok(PrivateCliScript { path, command })
}

#[cfg(not(target_os = "windows"))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(target_os = "windows")]
fn cmd_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn resolve_terminal(terminal: TerminalKind) -> TerminalKind {
    if !matches!(terminal, TerminalKind::Auto) {
        return terminal;
    }
    #[cfg(target_os = "macos")]
    return TerminalKind::Terminal;
    #[cfg(target_os = "windows")]
    return TerminalKind::WindowsTerminal;
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    TerminalKind::Shell
}

#[cfg(target_os = "macos")]
fn launch_cli_terminal(
    terminal: &TerminalKind,
    working_directory: &std::path::Path,
    command: &str,
) -> bool {
    if matches!(terminal, TerminalKind::Ghostty) {
        return Command::new("open")
            .args(ghostty_arguments(command, working_directory))
            .status()
            .is_ok_and(|status| status.success());
    }
    if matches!(terminal, TerminalKind::OxideTerm) {
        let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let mut candidates = Vec::new();
        for applications in [PathBuf::from("/Applications"), home.join("Applications")] {
            for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
                candidates.push(applications.join(format!(
                    "OxideTerm.app/Contents/Resources/cli-bin/{target}/oxideterm"
                )));
            }
        }
        candidates.push(home.join(".local/bin/oxideterm"));
        let Some(cli) = candidates.into_iter().find(|path| path.is_file()) else {
            return false;
        };
        let shell = terminal_shell();
        return Command::new(cli)
            .args(oxideterm_arguments(command, working_directory, &shell))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    }
    if matches!(terminal, TerminalKind::WezTerm) {
        let shell = terminal_shell();
        return Command::new("open")
            .args(["-na", "WezTerm", "--args", "start", "--cwd"])
            .arg(working_directory)
            .args(["--", &shell, shell_command_flag(&shell), command])
            .status()
            .is_ok_and(|status| status.success());
    }
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    let script = match terminal {
        TerminalKind::ITerm2 => format!(
            r#"tell application "iTerm2"
activate
create window with default profile
tell current session of current window to write text "{escaped}"
end tell"#
        ),
        _ => format!(
            r#"tell application "Terminal"
activate
do script "{escaped}"
end tell"#
        ),
    };
    Command::new("osascript")
        .args(["-e", script.as_str()])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "windows")]
fn launch_cli_terminal(
    terminal: &TerminalKind,
    working_directory: &std::path::Path,
    command: &str,
) -> bool {
    let working_directory = working_directory.to_string_lossy();
    match terminal {
        TerminalKind::PowerShell => Command::new("powershell")
            .args(["-NoExit", "-Command", command])
            .current_dir(working_directory.as_ref())
            .spawn()
            .is_ok(),
        TerminalKind::Pwsh => Command::new("pwsh")
            .args(["-NoExit", "-Command", command])
            .current_dir(working_directory.as_ref())
            .spawn()
            .is_ok(),
        TerminalKind::Cmd => Command::new("cmd")
            .args(["/K", command])
            .current_dir(working_directory.as_ref())
            .spawn()
            .is_ok(),
        _ => Command::new("wt")
            .args(["-d", working_directory.as_ref(), "cmd", "/K", command])
            .spawn()
            .is_ok(),
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn launch_cli_terminal(
    terminal: &TerminalKind,
    working_directory: &std::path::Path,
    command: &str,
) -> bool {
    let shell = terminal_shell();
    for (program, args) in linux_terminal_arguments(terminal) {
        if Command::new(program)
            .args(args)
            .args([shell.as_str(), shell_command_flag(&shell), command])
            .current_dir(working_directory)
            .spawn()
            .is_ok()
        {
            return true;
        }
    }
    false
}

#[cfg(any(unix, test))]
fn terminal_shell() -> String {
    env::var("SHELL")
        .ok()
        .filter(|shell| Path::new(shell).is_file())
        .unwrap_or_else(|| "/bin/sh".into())
}

#[cfg(any(unix, test))]
fn shell_command_flag(shell: &str) -> &'static str {
    match Path::new(shell).file_name().and_then(|name| name.to_str()) {
        Some("bash" | "zsh" | "fish") => "-lic",
        _ => "-lc",
    }
}

#[cfg(any(target_os = "macos", test))]
fn ghostty_arguments(command: &str, cwd: &Path) -> Vec<String> {
    let input = command
        .replace('\\', "\\\\")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    vec![
        "-na".into(),
        "Ghostty".into(),
        "--args".into(),
        "--quit-after-last-window-closed=true".into(),
        format!("--working-directory={}", cwd.display()),
        format!("--input=raw:{input}\\n"),
    ]
}

#[cfg(any(target_os = "macos", test))]
fn oxideterm_arguments(command: &str, cwd: &Path, shell: &str) -> Vec<String> {
    vec![
        "terminal".into(),
        "--cwd".into(),
        cwd.to_string_lossy().into_owned(),
        "--".into(),
        shell.into(),
        shell_command_flag(shell).into(),
        command.into(),
    ]
}

#[cfg(any(all(not(target_os = "macos"), not(target_os = "windows")), test))]
fn linux_terminal_arguments(preferred: &TerminalKind) -> Vec<(&'static str, Vec<&'static str>)> {
    let selected = match preferred {
        TerminalKind::GnomeTerminal => "gnome-terminal",
        TerminalKind::Konsole => "konsole",
        TerminalKind::XfceTerminal => "xfce4-terminal",
        TerminalKind::Ptyxis => "ptyxis",
        TerminalKind::GnomeConsole => "kgx",
        TerminalKind::Terminator => "terminator",
        TerminalKind::WezTerm => "wezterm",
        TerminalKind::Foot => "foot",
        TerminalKind::Ghostty => "ghostty",
        TerminalKind::XdgTerminal => "xdg-terminal-exec",
        _ => "",
    };
    let mut candidates = vec![
        ("gnome-terminal", vec!["--"]),
        ("konsole", vec!["-e"]),
        ("xfce4-terminal", vec!["-x"]),
        ("ghostty", vec!["-e"]),
        ("ptyxis", vec!["--"]),
        ("kgx", vec!["--"]),
        ("terminator", vec!["-x"]),
        ("wezterm", vec!["start", "--"]),
        ("foot", vec![]),
        ("x-terminal-emulator", vec!["-e"]),
        ("xdg-terminal-exec", vec!["--"]),
    ];
    if let Some(index) = candidates.iter().position(|(name, _)| *name == selected) {
        let selected = candidates.remove(index);
        candidates.insert(0, selected);
    }
    candidates
}

pub fn provider_can_direct_connect(provider: &ProviderConfig) -> bool {
    !provider_requires_relay(provider)
        && (provider.kind != ProviderKind::OfficialCodex
            || official_codex_auth_is_resolvable(provider))
        && !provider_endpoint_is_chat_completions(&provider.base_url)
        && provider_direct_auth_ref(provider).is_none_or(|auth_ref| {
            let auth_ref = auth_ref.trim();
            auth_ref.is_empty() || auth_ref.starts_with("env:") || auth_ref.starts_with("file:")
        })
}

pub fn provider_auto_prefers_relay(provider: &ProviderConfig) -> bool {
    provider_requires_relay(provider)
}

fn provider_requires_relay(provider: &ProviderConfig) -> bool {
    provider
        .account
        .as_ref()
        .and_then(|account| account.auth_mode.as_deref())
        == Some("azure_api_key")
        || codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
        || (matches!(provider.kind, ProviderKind::OfficialCodex)
            && provider_uses_agent_identity(provider))
}

pub fn provider_relay_reason(provider: &ProviderConfig) -> &'static str {
    if provider
        .account
        .as_ref()
        .and_then(|account| account.auth_mode.as_deref())
        == Some("azure_api_key")
    {
        return "Azure 的 GPT 模型与部署名称映射由 Companion 本地代理完成，不支持直连";
    }
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        return "ChatGPT 套餐授权仅通过 Companion 本地代理使用并自动续期";
    }
    if matches!(provider.kind, ProviderKind::OfficialCodex) {
        if provider_uses_agent_identity(provider) {
            return "Agent Identity 仅通过 Companion API 服务动态签名，不写入 Codex auth.json";
        }
        if provider_uses_codex_oauth(provider) {
            return "本地代理由 Companion 续期 OAuth token 并注入 Codex headers";
        }
        "本地代理由 Companion 注入官方个人访问令牌"
    } else if provider_relay_auth_ref(provider)
        .is_some_and(|auth_ref| auth_ref.starts_with("file:"))
    {
        "密钥保存在 Companion auth 文件中，需要 relay 注入 Authorization"
    } else {
        "该 provider 需要 Companion relay 能力"
    }
}

fn provider_relay_token_source(provider: &ProviderConfig) -> String {
    let source = provider_relay_auth_ref(provider)
        .map(str::trim)
        .filter(|auth_ref| !auth_ref.is_empty());
    if matches!(provider.kind, ProviderKind::OfficialCodex) {
        return format!(
            "Companion relay injection from official Codex provider {}",
            provider.name
        );
    }
    if let Some(env_var) = source.and_then(|auth_ref| auth_ref.strip_prefix("env:")) {
        return format!(
            "Companion relay injection from environment variable {} for provider {}",
            env_var.trim(),
            provider.name
        );
    }
    if source.is_some_and(|auth_ref| auth_ref.starts_with("file:")) {
        return format!(
            "Companion relay injection from Companion auth file for provider {}",
            provider.name
        );
    }
    format!(
        "Companion relay injection from selected provider {}",
        provider.name
    )
}

fn group_relay_token_source(group: &ProviderGroup, providers: &[ProviderConfig]) -> String {
    match providers {
        [] => format!(
            "Companion relay injection from active group {} with no enabled providers",
            group.name
        ),
        [provider] => provider_relay_token_source(provider),
        providers => {
            let names = providers
                .iter()
                .map(|provider| provider.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Companion relay injection from active group {} providers: {}",
                group.name, names
            )
        }
    }
}

pub(crate) fn relay_model_slugs(providers: &[ProviderConfig]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for model in providers
        .iter()
        .flat_map(|provider| provider.model_map.keys())
    {
        let model = model.trim();
        if !model.starts_with("gpt-") || !seen.insert(model.to_string()) {
            continue;
        }
        models.push(model.to_string());
    }
    models
}

pub(crate) fn relay_model_slugs_with_discovery(
    store: &codex_companion_core::ConfigStore,
    providers: &[ProviderConfig],
    policy: &codex_companion_core::AccountProtection,
) -> Vec<String> {
    let mut models = relay_model_slugs(providers);
    // The relay is a custom Codex provider even when it routes to official
    // accounts. Codex can use its bundled list instead of querying /models,
    // so mixed groups need the discovered union in model_catalog_json too.
    for slug in discover_relay_model_slugs_with_store(store, providers, policy) {
        if !models.contains(&slug) {
            models.push(slug);
        }
    }
    models
}

pub(crate) fn relay_official_auth_provider(
    config: &CompanionConfig,
    selected: &[ProviderConfig],
) -> Option<ProviderConfig> {
    let selected_official = selected
        .iter()
        .filter(|provider| matches!(provider.kind, ProviderKind::OfficialCodex))
        .collect::<Vec<_>>();
    if !selected_official.is_empty() {
        return selected_official
            .into_iter()
            .find(|provider| official_codex_oauth_is_resolvable(provider))
            .cloned();
    }

    let mut enabled_official = config
        .providers
        .values()
        .filter(|provider| provider.enabled)
        .filter(|provider| matches!(provider.kind, ProviderKind::OfficialCodex));
    let only = enabled_official.next()?.clone();
    (enabled_official.next().is_none() && official_codex_oauth_is_resolvable(&only)).then_some(only)
}

fn append_relay_auth_status(
    message: &mut String,
    status: &CodexOfficialAuthStatus,
    managed_model_catalog: bool,
) {
    if status.changed {
        message.push_str("；已解除旧版 auth.json 接管，官方 ChatGPT 登录保持独立");
    } else if status.ready {
        message.push_str("；官方 ChatGPT 登录保持原样，代理不会写入 auth.json");
    } else {
        message.push_str("；代理不会写入 auth.json，官方登录由 Codex 自身管理");
    }
    if managed_model_catalog {
        message.push_str("；已为中转模型启用 Ultra");
    } else {
        message.push_str("；未覆盖模型目录，模型列表与 Ultra 由 Codex 官方或用户目录决定");
    }
}

pub fn single_provider_group_id(provider: &ProviderConfig) -> String {
    format!("{SINGLE_PROVIDER_GROUP_PREFIX}{}", provider.id)
}

fn single_provider_group(provider: &ProviderConfig) -> ProviderGroup {
    ProviderGroup {
        id: single_provider_group_id(provider),
        name: format!("{} 单 Provider", provider.name),
        policy: GroupPolicy::Manual,
        provider_order: vec![provider.id.clone()],
        provider_weights: Default::default(),
        fallback_enabled: false,
        priority_failback_interval_seconds: 0,
        priority_failback_revision: 0,
        priority_failback_target_provider_id: None,
    }
}

pub(crate) fn direct_repair_target_provider_id(provider: &ProviderConfig) -> String {
    if matches!(provider.kind, ProviderKind::OfficialCodex) {
        CODEX_OPENAI_PROVIDER_ID.to_string()
    } else {
        provider.id.clone()
    }
}

fn repair_for_launch(
    codex_dir: &std::path::Path,
    target_provider_id: String,
    environment: &[(String, String)],
) -> RepairOutcome {
    if let Err(error) = crate::guardian::repair(
        codex_dir,
        &launch_environment_with_path(environment.to_vec()),
    ) {
        eprintln!("Guardian configuration validation skipped: {error}");
    }
    repair_state_for_launch(RepairOptions {
        codex_dir: codex_dir.to_path_buf(),
        history: true,
        plugins: true,
        dry_run: false,
        target_provider_id: Some(target_provider_id.clone()),
    })
    .unwrap_or_else(|error| {
        skipped_launch_repair(
            codex_dir,
            target_provider_id,
            format!("启动前修复未完成，已跳过且不阻塞 Codex 启动: {error}"),
        )
    })
}

fn repair_preview_requires_client_restart(
    codex_dir: &std::path::Path,
    target_provider_id: String,
) -> bool {
    repair_state_for_launch(RepairOptions {
        codex_dir: codex_dir.to_path_buf(),
        history: true,
        plugins: true,
        dry_run: true,
        target_provider_id: Some(target_provider_id),
    })
    .is_ok_and(|repair| {
        repair.plan.history_lines > 0
            || repair.plan.state_rows > 0
            || (!repair.plan.source_provider_ids.is_empty() && repair.plan.plugin_files > 0)
    })
}

fn repair_requires_client_restart(repair: &RepairOutcome) -> bool {
    repair.migrated_history_files > 0
        || repair.migrated_plugin_files > 0
        || repair.migrated_state_rows > 0
}

fn skipped_launch_repair(
    codex_dir: &std::path::Path,
    target_provider_id: String,
    reason: String,
) -> RepairOutcome {
    RepairOutcome {
        plan: RepairPlan {
            codex_dir: codex_dir.to_path_buf(),
            target_provider_id,
            history_files: 0,
            history_lines: 0,
            plugin_files: 0,
            state_rows: 0,
            source_provider_ids: Vec::new(),
            dry_run: false,
        },
        backup_root: None,
        migrated_history_files: 0,
        migrated_history_lines: 0,
        migrated_plugin_files: 0,
        migrated_state_rows: 0,
        skipped_reason: Some(reason),
    }
}

fn relay_restart_required(
    relay_installed: bool,
    previous_launch_mode: Option<&CodexLaunchMode>,
    pending_relay_restart: bool,
) -> bool {
    !relay_installed
        || pending_relay_restart
        || matches!(previous_launch_mode, Some(CodexLaunchMode::ProviderDirect))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexProcessAction {
    None,
    Start,
    Restart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CodexProcessLaunch {
    action: CodexProcessAction,
    succeeded: bool,
    skipped: bool,
}

impl CodexProcessLaunch {
    fn none() -> Self {
        Self {
            action: CodexProcessAction::None,
            succeeded: false,
            skipped: false,
        }
    }

    fn codex_started(self) -> bool {
        !matches!(self.action, CodexProcessAction::None) && self.succeeded
    }
}

fn codex_process_action(restart_required: bool, codex_running: bool) -> CodexProcessAction {
    if restart_required {
        CodexProcessAction::Restart
    } else if codex_running {
        CodexProcessAction::None
    } else {
        CodexProcessAction::Start
    }
}

pub(crate) fn restart_codex_if_running() -> bool {
    let target = CodexLaunchTarget::from_env();
    if target.skip_restart || !codex_running(&target) {
        return false;
    }
    stop_codex(&target);
    thread::sleep(Duration::from_millis(650));
    start_codex(&target)
}

fn ensure_codex_started_with_environment(
    restart_required: bool,
    environment: Vec<(String, String)>,
) -> CodexProcessLaunch {
    let mut target = CodexLaunchTarget::from_env();
    target.environment = launch_environment_with_path(environment);
    let running = codex_running(&target);
    let action = codex_process_action(restart_required, running);
    if matches!(action, CodexProcessAction::None) {
        return CodexProcessLaunch::none();
    }
    if target.skip_restart {
        return CodexProcessLaunch {
            action,
            succeeded: false,
            skipped: true,
        };
    }
    let succeeded = match action {
        CodexProcessAction::None => false,
        CodexProcessAction::Start => start_codex(&target),
        CodexProcessAction::Restart => {
            if running {
                stop_codex(&target);
                thread::sleep(Duration::from_millis(650));
            }
            start_codex(&target)
        }
    };
    CodexProcessLaunch {
        action,
        succeeded,
        skipped: false,
    }
}

fn stop_codex_before_repair(restart_required: bool) {
    if !restart_required {
        return;
    }
    let target = CodexLaunchTarget::from_env();
    if target.skip_restart || !codex_running(&target) {
        return;
    }
    stop_codex(&target);
    thread::sleep(Duration::from_millis(650));
}

fn stop_codex_and_wait(target: &CodexLaunchTarget) {
    stop_codex(target);
    for _ in 0..12 {
        thread::sleep(Duration::from_millis(100));
        if !codex_running(target) {
            return;
        }
    }
}

fn manages_client_for_codex_dir(codex_dir: &Path) -> bool {
    default_codex_dir().is_ok_and(|default| default == codex_dir)
}

fn restart_client_after_direct_failure(target: &CodexLaunchTarget, client_was_running: bool) {
    if !client_was_running || target.skip_restart {
        return;
    }
    thread::sleep(Duration::from_millis(300));
    let _ = start_codex(target);
}

fn direct_launch_message(provider_name: &str, codex_launch: CodexProcessLaunch) -> String {
    if codex_launch.codex_started() {
        return format!(
            "已直连启动 provider {provider_name}，并已重启 {CODEX_CLIENT_DISPLAY_NAME} 以载入账号/API Key"
        );
    }
    if codex_launch.skipped {
        return format!(
            "已写入直连 provider {provider_name}；当前配置跳过自动启停，请手动启动/重启 {CODEX_CLIENT_DISPLAY_NAME}"
        );
    }
    format!(
        "已写入直连 provider {provider_name}；直连模式需要启动/重启 {CODEX_CLIENT_DISPLAY_NAME} 后才会生效"
    )
}

fn with_codex_status(message: String, codex_status: &str) -> String {
    if codex_status.trim().is_empty() || message.contains(codex_status) {
        message
    } else {
        format!("{message}；{codex_status}")
    }
}

fn relay_launch_message(
    target_kind: &str,
    target_name: &str,
    restart_required: bool,
    codex_launch: CodexProcessLaunch,
) -> String {
    if restart_required {
        if codex_launch.codex_started() {
            return format!(
                "已通过本地代理启动 {target_kind} {target_name}，并已重启 {CODEX_CLIENT_DISPLAY_NAME}"
            );
        }
        if codex_launch.skipped {
            return format!(
                "已写入本地代理启动配置；当前配置跳过自动启停，请手动启动/重启 {CODEX_CLIENT_DISPLAY_NAME} 后使用 {target_kind} {target_name}"
            );
        }
        return format!(
            "已写入本地代理启动配置；请启动/重启 {CODEX_CLIENT_DISPLAY_NAME} 后使用 {target_kind} {target_name}"
        );
    }

    match codex_launch.action {
        CodexProcessAction::None => {
            format!("已切换本地代理到 {target_kind} {target_name}，Codex 已在本地代理模式运行，无需重启")
        }
        CodexProcessAction::Start if codex_launch.succeeded => {
            format!(
                "已切换本地代理到 {target_kind} {target_name}，并已启动 {CODEX_CLIENT_DISPLAY_NAME}"
            )
        }
        CodexProcessAction::Start if codex_launch.skipped => {
            format!("已写入本地代理启动配置；当前配置跳过自动启停，请手动启动 {CODEX_CLIENT_DISPLAY_NAME} 后使用 {target_kind} {target_name}")
        }
        CodexProcessAction::Start => {
            format!("已写入本地代理启动配置；{CODEX_CLIENT_DISPLAY_NAME} 未在运行且自动启动失败，请手动启动后使用 {target_kind} {target_name}")
        }
        CodexProcessAction::Restart => {
            format!("已写入本地代理启动配置；请启动/重启 {CODEX_CLIENT_DISPLAY_NAME} 后使用 {target_kind} {target_name}")
        }
    }
}

#[derive(Debug, Clone)]
struct CodexLaunchTarget {
    app_names: Vec<String>,
    command: Option<String>,
    process_match: Option<String>,
    skip_restart: bool,
    environment: Vec<(String, String)>,
}

impl CodexLaunchTarget {
    fn from_env() -> Self {
        let command = env_text("CODEX_COMPANION_CLIENT_COMMAND")
            .or_else(|| env_text("CODEX_COMPANION_CODEX_COMMAND"));
        let app_data_dir = env_text("CODEX_COMPANION_CLIENT_APP_DATA")
            .or_else(|| env_text("CODEX_COMPANION_CODEX_APP_DATA"))
            .or_else(|| env_text("DEV_CODEX_APP_DATA"));
        let process_match = env_text("CODEX_COMPANION_CLIENT_PROCESS_MATCH")
            .or_else(|| env_text("CODEX_COMPANION_CODEX_PROCESS_MATCH"))
            .or_else(|| app_data_dir.map(|path| format!("--user-data-dir={path}")));
        let explicit_app_name = env_text("CODEX_COMPANION_CLIENT_APP_NAME")
            .or_else(|| env_text("CODEX_COMPANION_CODEX_APP_NAME"));
        Self {
            environment: launch_environment_with_path(
                codex_companion_core::desktop_proxy_environment(),
            ),
            app_names: explicit_app_name.map(|name| vec![name]).unwrap_or_else(|| {
                command
                    .is_none()
                    .then(default_codex_app_names)
                    .unwrap_or_default()
            }),
            command,
            process_match,
            skip_restart: env_flag("CODEX_COMPANION_SKIP_CLIENT_RESTART")
                || env_flag("CODEX_COMPANION_SKIP_CODEX_RESTART"),
        }
    }
}

fn default_codex_app_names() -> Vec<String> {
    vec![
        CHATGPT_APP_NAME.to_string(),
        LEGACY_CODEX_APP_NAME.to_string(),
    ]
}

fn env_text(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    env_text(name).is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[cfg(target_os = "macos")]
fn codex_running(target: &CodexLaunchTarget) -> bool {
    if let Some(pattern) = target.process_match.as_deref() {
        return process_match_running(pattern);
    }
    target
        .app_names
        .iter()
        .any(|app_name| process_name_running(app_name))
}

#[cfg(target_os = "windows")]
fn codex_running(target: &CodexLaunchTarget) -> bool {
    if let Some(pattern) = target.process_match.as_deref() {
        return process_match_running(pattern);
    }
    Command::new("tasklist").output().is_ok_and(|output| {
        if !output.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
        target.app_names.iter().any(|app_name| {
            let image_name = windows_image_name(app_name);
            stdout.contains(&image_name.to_ascii_lowercase())
        })
    })
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn codex_running(target: &CodexLaunchTarget) -> bool {
    if let Some(pattern) = target.process_match.as_deref() {
        return process_match_running(pattern);
    }
    target
        .app_names
        .iter()
        .any(|app_name| process_name_running(app_name))
}

#[cfg(target_os = "macos")]
fn stop_codex(target: &CodexLaunchTarget) {
    if let Some(pattern) = target.process_match.as_deref() {
        kill_process_match(pattern);
        return;
    }
    for app_name in &target.app_names {
        let _ = Command::new("osascript")
            .arg("-e")
            .arg(format!(r#"tell application "{app_name}" to quit"#))
            .status();
        let _ = Command::new("pkill").args(["-x", app_name]).status();
    }
}

#[cfg(target_os = "windows")]
fn stop_codex(target: &CodexLaunchTarget) {
    if let Some(pattern) = target.process_match.as_deref() {
        kill_process_match(pattern);
        return;
    }
    for app_name in &target.app_names {
        let image_name = windows_image_name(app_name);
        let _ = Command::new("taskkill")
            .args(["/IM", image_name.as_str(), "/F"])
            .status();
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn stop_codex(target: &CodexLaunchTarget) {
    if let Some(pattern) = target.process_match.as_deref() {
        kill_process_match(pattern);
        return;
    }
    for app_name in &target.app_names {
        let _ = Command::new("pkill").arg(app_name).status();
    }
}

#[cfg(target_os = "windows")]
fn windows_image_name(app_name: &str) -> String {
    if app_name.to_ascii_lowercase().ends_with(".exe") {
        app_name.to_string()
    } else {
        format!("{app_name}.exe")
    }
}

#[cfg(any(
    target_os = "macos",
    all(not(target_os = "windows"), not(target_os = "macos"))
))]
fn process_match_running(pattern: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", "--", pattern])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(any(
    target_os = "macos",
    all(not(target_os = "windows"), not(target_os = "macos"))
))]
fn process_name_running(name: &str) -> bool {
    Command::new("pgrep")
        .args(["-x", name])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(any(
    target_os = "macos",
    all(not(target_os = "windows"), not(target_os = "macos"))
))]
fn kill_process_match(pattern: &str) {
    let _ = Command::new("pkill").args(["-f", "--", pattern]).status();
}

#[cfg(target_os = "windows")]
fn process_match_running(pattern: &str) -> bool {
    let script = format!(
        "$pattern = '{}'; $found = Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -and $_.CommandLine.Contains($pattern) }} | Select-Object -First 1; if ($found) {{ exit 0 }} else {{ exit 1 }}",
        powershell_single_quote(pattern)
    );
    Command::new("powershell")
        .args(["-NoProfile", "-Command", script.as_str()])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "windows")]
fn kill_process_match(pattern: &str) {
    let script = format!(
        "$pattern = '{}'; Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -and $_.CommandLine.Contains($pattern) }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}",
        powershell_single_quote(pattern)
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-Command", script.as_str()])
        .status();
}

#[cfg(target_os = "windows")]
fn powershell_single_quote(value: &str) -> String {
    value.replace('\'', "''")
}

fn launch_environment_with_path(mut environment: Vec<(String, String)>) -> Vec<(String, String)> {
    if cfg!(target_os = "macos") {
        let mut paths: Vec<PathBuf> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        for path in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ] {
            let path = PathBuf::from(path);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        if let Ok(path) = std::env::join_paths(paths) {
            environment.push(("PATH".into(), path.to_string_lossy().into_owned()));
        }
    }
    environment
}

// Use one environment adapter for direct processes on every platform.
fn client_command(program: &str, proxy_environment: &[(String, String)]) -> Command {
    let mut command = Command::new(program);
    command.envs(proxy_environment.iter().cloned());
    command
}

#[cfg(target_os = "macos")]
fn start_codex(target: &CodexLaunchTarget) -> bool {
    let proxy_environment = target.environment.clone();
    if let Some(command) = target.command.as_deref() {
        return client_command("/bin/sh", &proxy_environment)
            .args(["-lc", command])
            .spawn()
            .is_ok();
    }
    target.app_names.iter().any(|app_name| {
        let mut command = Command::new("open");
        command.args(["-a", app_name]);
        for (key, value) in &proxy_environment {
            command.arg("--env").arg(format!("{key}={value}"));
        }
        command.status().is_ok_and(|status| status.success())
    }) || client_command("codex", &proxy_environment).spawn().is_ok()
}

#[cfg(target_os = "windows")]
fn start_codex(target: &CodexLaunchTarget) -> bool {
    let proxy_environment = target.environment.clone();
    if let Some(command) = target.command.as_deref() {
        return client_command("cmd", &proxy_environment)
            .args(["/C", "start", "", "cmd", "/C", command])
            .status()
            .is_ok_and(|status| status.success());
    }
    if start_windows_store_codex_app(&proxy_environment) {
        return true;
    }
    target.app_names.iter().any(|app_name| {
        client_command("cmd", &proxy_environment)
            .args(["/C", "start", "", app_name])
            .status()
            .is_ok_and(|status| status.success())
    }) || client_command("codex", &proxy_environment).spawn().is_ok()
}

#[cfg(target_os = "windows")]
fn start_windows_store_codex_app(proxy_environment: &[(String, String)]) -> bool {
    const SCRIPT: &str = r#"$entry = Get-StartApps |
  Where-Object {
    $_.AppID -like 'OpenAI.ChatGPT*' -or
    $_.AppID -like 'OpenAI.Codex_*' -or
    $_.Name -like 'ChatGPT*' -or
    $_.Name -like 'Codex*'
  } |
  Sort-Object @{ Expression = { if ($_.AppID -like 'OpenAI.ChatGPT*' -or $_.Name -like 'ChatGPT*') { 0 } else { 1 } } }, Name |
  Select-Object -First 1
if (-not $entry -or [string]::IsNullOrWhiteSpace($entry.AppID)) { exit 1 }
# Explorer activation loses per-launch environment variables. Resolve the
# packaged desktop executable and launch it as a child of this process.
$family, $applicationId = $entry.AppID -split '!', 2
$package = Get-AppxPackage | Where-Object { $_.PackageFamilyName -eq $family } | Select-Object -First 1
if (-not $package) { exit 1 }
$manifest = Get-AppxPackageManifest -Package $package.PackageFullName
$application = $manifest.Package.Applications.Application | Where-Object { $_.Id -eq $applicationId } | Select-Object -First 1
if (-not $application -or [string]::IsNullOrWhiteSpace($application.Executable)) { exit 1 }
$executable = Join-Path $package.InstallLocation $application.Executable
if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) { exit 1 }
Start-Process -FilePath $executable -WorkingDirectory $package.InstallLocation -ErrorAction Stop
exit 0"#;
    client_command("powershell", proxy_environment)
        .args(["-NoProfile", "-Command", SCRIPT])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn start_codex(target: &CodexLaunchTarget) -> bool {
    let proxy_environment = target.environment.clone();
    if let Some(command) = target.command.as_deref() {
        return client_command("sh", &proxy_environment)
            .args(["-lc", command])
            .spawn()
            .is_ok();
    }
    target
        .app_names
        .iter()
        .any(|app_name| client_command(app_name, &proxy_environment).spawn().is_ok())
        || client_command("codex", &proxy_environment).spawn().is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_argv_preserves_paths_and_uses_each_execute_protocol() {
        let path = std::path::Path::new("/tmp/project ' $(not-a-command)");
        let command = "sh '/tmp/private script.sh'";
        let ghostty = super::ghostty_arguments(command, path);
        assert!(ghostty.contains(&format!("--input=raw:{command}\\n")));
        assert!(!ghostty.iter().any(|argument| argument == "-e"));
        let oxide = super::oxideterm_arguments(command, path, "/bin/zsh");
        assert_eq!(
            &oxide[..4],
            &["terminal", "--cwd", "/tmp/project ' $(not-a-command)", "--"]
        );
        assert_eq!(&oxide[4..], &["/bin/zsh", "-lic", command]);
        let linux = super::linux_terminal_arguments(&super::TerminalKind::XfceTerminal);
        assert_eq!(linux[0], ("xfce4-terminal", vec!["-x"]));
        assert!(linux.contains(&("ptyxis", vec!["--"])));
        assert!(linux.contains(&("kgx", vec!["--"])));
        assert!(linux.contains(&("wezterm", vec!["start", "--"])));
        assert!(linux.contains(&("foot", vec![])));
        assert_eq!(linux.last(), Some(&("xdg-terminal-exec", vec!["--"])));
    }
    #[cfg(unix)]
    #[test]
    fn private_cli_script_quotes_credentials_and_removes_itself_before_starting() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("space ' $ directory");
        let output = root.path().join("result.txt");
        let payload = "http://user:pa'ss\"$(touch SHOULD_NOT_EXIST)@localhost:1234";
        let command = format!(
            "printf '%s' \"$HTTP_PROXY\" > {}",
            super::shell_quote(&output.to_string_lossy())
        );
        let script = super::private_cli_script(
            &directory,
            &command,
            &[("HTTP_PROXY".into(), payload.into())],
            &super::TerminalKind::Shell,
        )
        .unwrap();
        assert!(!script.command.contains(payload));
        assert_eq!(
            std::fs::metadata(&script.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(std::process::Command::new("sh")
            .args(["-c", &script.command])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success());
        assert_eq!(std::fs::read_to_string(output).unwrap(), payload);
        assert!(!script.path.exists());
        assert!(!root.path().join("SHOULD_NOT_EXIST").exists());
    }

    use super::*;
    use codex_companion_core::{
        default_refresh_interval_seconds, ConfigStore, HealthStatusKind, ProviderAccountInfo,
        ProviderHealth, DEFAULT_GROUP_ID,
    };
    use std::collections::BTreeMap;
    use std::fs;

    #[test]
    fn client_commands_keep_proxy_values_out_of_shell_arguments() {
        let environment = vec![
            (
                "HTTPS_PROXY".to_string(),
                "http://user:p&ss@proxy.example:8080".to_string(),
            ),
            (
                "NO_PROXY".to_string(),
                "localhost,127.0.0.1,::1".to_string(),
            ),
        ];
        let command = client_command("codex", &environment);
        assert_eq!(command.get_args().count(), 0);
        for (key, value) in environment {
            assert!(command
                .get_envs()
                .any(|(name, actual)| name == std::ffi::OsStr::new(&key)
                    && actual == Some(std::ffi::OsStr::new(&value))));
        }
    }

    #[cfg(unix)]
    #[test]
    fn launched_child_receives_proxy_and_loopback_exceptions() {
        let environment = vec![
            (
                "HTTPS_PROXY".to_string(),
                "http://proxy.example:8080".to_string(),
            ),
            (
                "NO_PROXY".to_string(),
                "localhost,127.0.0.1,::1".to_string(),
            ),
        ];
        let output = client_command("sh", &environment)
            .args(["-c", "printf '%s|%s' \"$HTTPS_PROXY\" \"$NO_PROXY\""])
            .output()
            .expect("child process");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "http://proxy.example:8080|localhost,127.0.0.1,::1"
        );
    }

    #[cfg(windows)]
    #[test]
    fn launched_windows_child_receives_proxy_and_loopback_exceptions() {
        let environment = vec![
            (
                "HTTPS_PROXY".to_string(),
                "http://proxy.example:8080".to_string(),
            ),
            (
                "NO_PROXY".to_string(),
                "localhost,127.0.0.1,::1".to_string(),
            ),
        ];
        let output = client_command("cmd", &environment)
            .args(["/C", "echo %HTTPS_PROXY% %NO_PROXY%"])
            .output()
            .expect("child process");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            "http://proxy.example:8080 localhost,127.0.0.1,::1"
        );
    }

    fn provider(kind: ProviderKind, auth_ref: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            id: "p1".to_string(),
            name: "Provider".to_string(),
            kind,
            base_url: "https://example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: auth_ref.map(ToOwned::to_owned),
            direct_auth_ref: auth_ref
                .filter(|auth_ref| auth_ref.starts_with("env:"))
                .map(ToOwned::to_owned),
            model_map: BTreeMap::new(),
            priority: 100,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        }
    }

    fn write_official_auth(directory: &Path, name: &str) -> String {
        let path = directory.join(format!("{name}.json"));
        fs::write(
            &path,
            serde_json::json!({
                "tokens": {
                    "access_token": format!("{name}-access"),
                    "refresh_token": format!("{name}-refresh")
                }
            })
            .to_string(),
        )
        .expect("official auth");
        format!("file:{}", path.display())
    }

    #[test]
    fn official_oauth_can_use_codex_native_direct_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_ref = write_official_auth(temp.path(), "official");
        let provider = provider(ProviderKind::OfficialCodex, Some(&auth_ref));

        assert!(provider_can_direct_connect(&provider));
    }

    #[test]
    fn official_oauth_auto_mode_prefers_codex_native_direct_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_ref = write_official_auth(temp.path(), "official");
        let official = provider(ProviderKind::OfficialCodex, Some(&auth_ref));

        assert!(!provider_auto_prefers_relay(&official));
        assert!(!provider_auto_prefers_relay(&provider(
            ProviderKind::OpenAiCompatible,
            None
        )));
    }

    #[test]
    fn official_oauth_direct_launch_uses_native_openai_without_localhost_relay() {
        let temp = tempfile::tempdir().expect("tempdir");
        let codex_dir = temp.path().join("codex");
        fs::create_dir_all(&codex_dir).expect("codex dir");
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"legacy\"\n",
        )
        .expect("initial config");
        let auth_ref = write_official_auth(temp.path(), "official");
        let mut official = provider(ProviderKind::OfficialCodex, Some(&auth_ref));
        official.id = "official".to_string();
        official.name = "Official Account".to_string();
        let store = ConfigStore::new(temp.path().join("companion.json"));
        store
            .update(|config| {
                config
                    .providers
                    .insert(official.id.clone(), official.clone());
                Ok(())
            })
            .expect("provider config");
        let daemon = CompanionDaemon::new(store);

        let outcome = daemon
            .launch_provider_with_mode(
                &official.id,
                Some(codex_dir.clone()),
                ProviderLaunchMode::Direct,
            )
            .expect("native direct launch");

        assert_eq!(outcome.mode, CodexLaunchMode::ProviderDirect);
        assert_eq!(outcome.target_provider_id, CODEX_OPENAI_PROVIDER_ID);
        let config = fs::read_to_string(codex_dir.join("config.toml")).expect("direct config");
        assert!(config.contains("model_provider = \"openai\""), "{config}");
        assert!(!config.contains("codex-companion"), "{config}");
        assert!(!config.contains("127.0.0.1"), "{config}");
        let auth: serde_json::Value =
            serde_json::from_slice(&fs::read(codex_dir.join("auth.json")).expect("native auth"))
                .expect("auth json");
        assert_eq!(auth["tokens"]["access_token"], "official-access");
        assert_eq!(auth["tokens"]["refresh_token"], "official-refresh");
    }

    #[test]
    fn official_pat_can_use_direct_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("pat.json");
        fs::write(
            &auth_path,
            r#"{"auth_mode":"pat","tokens":{"access_token":"personal-token"}}"#,
        )
        .expect("PAT auth");
        let mut pat = provider(
            ProviderKind::OfficialCodex,
            Some(&format!("file:{}", auth_path.display())),
        );
        pat.account = Some(ProviderAccountInfo {
            auth_mode: Some("pat".to_string()),
            ..ProviderAccountInfo::default()
        });

        assert!(provider_can_direct_connect(&pat));
        assert!(!provider_auto_prefers_relay(&pat));
    }

    #[test]
    fn official_pat_without_resolvable_credentials_cannot_direct_connect() {
        let mut pat = provider(
            ProviderKind::OfficialCodex,
            Some("file:/tmp/missing-pat.json"),
        );
        pat.account = Some(ProviderAccountInfo {
            auth_mode: Some("pat".to_string()),
            ..ProviderAccountInfo::default()
        });

        assert!(!provider_can_direct_connect(&pat));
    }

    #[test]
    fn file_api_key_auth_can_direct_connect() {
        let provider = provider(ProviderKind::OpenAiCompatible, Some("file:/tmp/key.json"));
        assert!(provider_can_direct_connect(&provider));
    }

    #[test]
    fn env_auth_can_direct_connect() {
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            Some("env:OPENROUTER_API_KEY"),
        );
        assert!(provider_can_direct_connect(&provider));
    }

    #[test]
    fn chat_completions_only_provider_requires_relay() {
        let mut provider = provider(
            ProviderKind::OpenAiCompatible,
            Some("env:OPENROUTER_API_KEY"),
        );
        provider.base_url = "https://example.com/v1/chat/completions".to_string();

        assert!(!provider_can_direct_connect(&provider));
    }

    #[test]
    fn relay_launch_requires_restart_after_direct_launch() {
        assert!(relay_restart_required(
            true,
            Some(&CodexLaunchMode::ProviderDirect),
            false
        ));
    }

    #[test]
    fn relay_launch_can_hot_switch_after_relay_launch() {
        assert!(!relay_restart_required(
            true,
            Some(&CodexLaunchMode::ProviderRelay),
            false
        ));
    }

    #[test]
    fn relay_launch_requires_restart_when_marked_pending() {
        assert!(relay_restart_required(
            true,
            Some(&CodexLaunchMode::ProviderRelay),
            true
        ));
    }

    #[test]
    fn relay_launch_requires_restart_after_session_provider_repair() {
        let repair = RepairOutcome {
            plan: RepairPlan {
                codex_dir: PathBuf::from("/tmp/codex"),
                target_provider_id: COMPANION_PROVIDER_ID.to_string(),
                history_files: 1,
                history_lines: 0,
                plugin_files: 0,
                state_rows: 1,
                source_provider_ids: vec!["openai".to_string()],
                dry_run: false,
            },
            backup_root: Some(PathBuf::from("/tmp/backup")),
            migrated_history_files: 0,
            migrated_history_lines: 0,
            migrated_plugin_files: 0,
            migrated_state_rows: 1,
            skipped_reason: None,
        };

        assert!(repair_requires_client_restart(&repair));
    }

    #[test]
    fn relay_launch_preview_leaves_legacy_jsonl_for_manual_repair() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        fs::write(
            sessions.join("session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"openai\"}}\n",
        )
        .expect("session");

        assert!(!repair_preview_requires_client_restart(
            temp.path(),
            COMPANION_PROVIDER_ID.to_string(),
        ));
    }

    #[test]
    fn relay_launch_preview_keeps_current_sessions_hot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).expect("sessions");
        fs::write(
            sessions.join("session.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s1\",\"model_provider\":\"codex-companion\"}}\n",
        )
        .expect("session");

        assert!(!repair_preview_requires_client_restart(
            temp.path(),
            COMPANION_PROVIDER_ID.to_string(),
        ));
    }

    #[test]
    fn relay_launch_starts_codex_when_not_running() {
        assert_eq!(
            codex_process_action(false, false),
            CodexProcessAction::Start
        );
    }

    #[test]
    fn relay_launch_noops_only_when_codex_is_running() {
        assert_eq!(codex_process_action(false, true), CodexProcessAction::None);
    }

    #[test]
    fn relay_launch_restart_beats_running_state() {
        assert_eq!(
            codex_process_action(true, true),
            CodexProcessAction::Restart
        );
    }

    #[test]
    fn relay_launch_message_mentions_hot_start() {
        let message = relay_launch_message(
            "provider",
            "Provider",
            false,
            CodexProcessLaunch {
                action: CodexProcessAction::Start,
                succeeded: true,
                skipped: false,
            },
        );
        assert!(message.contains("并已启动 ChatGPT / Codex"));
    }

    #[test]
    fn relay_auth_message_reports_managed_ultra_catalog_separately() {
        let mut message = String::new();
        append_relay_auth_status(
            &mut message,
            &CodexOfficialAuthStatus {
                ready: true,
                changed: true,
                source_provider_id: Some("official".to_string()),
            },
            true,
        );

        assert!(message.contains("官方 ChatGPT 登录保持独立"));
        assert!(message.contains("已为中转模型启用 Ultra"));
    }

    #[test]
    fn relay_auth_message_does_not_promise_ultra_for_user_catalog() {
        let mut message = String::new();
        append_relay_auth_status(
            &mut message,
            &CodexOfficialAuthStatus {
                ready: true,
                changed: false,
                source_provider_id: None,
            },
            false,
        );

        assert!(message.contains("官方 ChatGPT 登录保持原样"));
        assert!(message.contains("模型列表与 Ultra 由 Codex 官方或用户目录决定"));
        assert!(!message.contains("已为中转模型启用 Ultra"));
    }

    #[test]
    fn default_client_names_prefer_chatgpt_and_keep_legacy_codex() {
        assert_eq!(
            default_codex_app_names(),
            vec![
                CHATGPT_APP_NAME.to_string(),
                LEGACY_CODEX_APP_NAME.to_string()
            ]
        );
    }

    #[test]
    fn launch_message_includes_codex_token_source_status() {
        let message = with_codex_status(
            "已写入直连 provider Provider".to_string(),
            "Codex 已直连 provider: Provider；Token source: API key file copied into Codex auth.json；warning: direct API key mode",
        );
        assert!(message.contains("Token source: API key file"));
        assert!(message.contains("warning: direct API key mode"));
    }

    #[test]
    fn relay_token_source_uses_selected_provider_auth_ref() {
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            Some("env:OPENROUTER_API_KEY"),
        );
        let source = provider_relay_token_source(&provider);

        assert!(source.contains("environment variable OPENROUTER_API_KEY"));
        assert!(source.contains("Provider"));
    }

    #[test]
    fn relay_catalog_uses_declared_client_model_names() {
        let mut first = provider(ProviderKind::RelayProvider, None);
        first
            .model_map
            .insert("gpt-5.6-sol".to_string(), "upstream-sol".to_string());
        first
            .model_map
            .insert("default".to_string(), "upstream-default".to_string());
        let mut second = provider(ProviderKind::RelayProvider, None);
        second
            .model_map
            .insert("gpt-5.6-sol".to_string(), "other-sol".to_string());
        second
            .model_map
            .insert("gpt-5.6-terra".to_string(), "upstream-terra".to_string());

        assert_eq!(
            relay_model_slugs(&[first, second]),
            vec!["gpt-5.6-sol", "gpt-5.6-terra"]
        );
    }

    #[test]
    fn relay_group_with_official_account_keeps_declared_relay_models() {
        let official = provider(ProviderKind::OfficialCodex, None);
        let mut relay = provider(ProviderKind::RelayProvider, None);
        relay
            .model_map
            .insert("gpt-5.6-sol".to_string(), "gpt-5.6-sol".to_string());

        assert_eq!(relay_model_slugs(&[official, relay]), vec!["gpt-5.6-sol"]);
    }

    #[test]
    fn relay_auth_prefers_the_first_official_account_in_the_selected_group() {
        let temp = tempfile::tempdir().expect("tempdir");
        let outside_ref = write_official_auth(temp.path(), "outside");
        let selected_first_ref = write_official_auth(temp.path(), "selected-first");
        let selected_second_ref = write_official_auth(temp.path(), "selected-second");
        let mut outside = provider(ProviderKind::OfficialCodex, Some(&outside_ref));
        outside.id = "outside".to_string();
        let mut selected_first = provider(ProviderKind::OfficialCodex, Some(&selected_first_ref));
        selected_first.id = "selected-first".to_string();
        let mut selected_second = provider(ProviderKind::OfficialCodex, Some(&selected_second_ref));
        selected_second.id = "selected-second".to_string();
        let mut config = CompanionConfig::default();
        for account in [&outside, &selected_first, &selected_second] {
            config.providers.insert(account.id.clone(), account.clone());
        }

        let source = relay_official_auth_provider(
            &config,
            &[selected_first.clone(), selected_second.clone()],
        )
        .expect("selected official source");

        assert_eq!(source.id, selected_first.id);
    }

    #[test]
    fn relay_auth_skips_an_invalid_selected_account() {
        let temp = tempfile::tempdir().expect("tempdir");
        let invalid_ref = format!("file:{}", temp.path().join("missing.json").display());
        let valid_ref = write_official_auth(temp.path(), "valid");
        let mut invalid = provider(ProviderKind::OfficialCodex, Some(&invalid_ref));
        invalid.id = "invalid".to_string();
        let mut valid = provider(ProviderKind::OfficialCodex, Some(&valid_ref));
        valid.id = "valid".to_string();
        let mut config = CompanionConfig::default();
        for account in [&invalid, &valid] {
            config.providers.insert(account.id.clone(), account.clone());
        }

        let source = relay_official_auth_provider(&config, &[invalid, valid.clone()])
            .expect("valid selected official source");

        assert_eq!(source.id, valid.id);
    }

    #[test]
    fn relay_auth_uses_only_enabled_official_account_outside_the_group() {
        let temp = tempfile::tempdir().expect("tempdir");
        let official_ref = write_official_auth(temp.path(), "official");
        let mut official = provider(ProviderKind::OfficialCodex, Some(&official_ref));
        official.id = "official".to_string();
        let selected = provider(ProviderKind::RelayProvider, Some("file:/tmp/relay.json"));
        let mut config = CompanionConfig::default();
        config
            .providers
            .insert(official.id.clone(), official.clone());
        config
            .providers
            .insert(selected.id.clone(), selected.clone());

        let source = relay_official_auth_provider(&config, &[selected]).expect("official source");

        assert_eq!(source.id, official.id);
    }

    #[test]
    fn relay_auth_does_not_guess_between_unselected_official_accounts() {
        let mut first = provider(ProviderKind::OfficialCodex, Some("file:/tmp/first.json"));
        first.id = "first".to_string();
        let mut second = provider(ProviderKind::OfficialCodex, Some("file:/tmp/second.json"));
        second.id = "second".to_string();
        let selected = provider(ProviderKind::RelayProvider, Some("file:/tmp/relay.json"));
        let mut config = CompanionConfig::default();
        for account in [&first, &second, &selected] {
            config.providers.insert(account.id.clone(), account.clone());
        }

        assert!(relay_official_auth_provider(&config, &[selected]).is_none());
    }

    #[test]
    fn relay_install_restarts_only_when_startup_state_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let relay = RelayConfig::default();
        let sol = vec!["gpt-5.6-sol".to_string()];

        let first = install_relay_for_launch(temp.path(), &relay, "test", &sol, None, true)
            .expect("first install");
        assert!(first.client_restart_required);

        let second = install_relay_for_launch(temp.path(), &relay, "test", &sol, None, true)
            .expect("same install");
        assert!(!second.client_restart_required);

        let terra = vec!["gpt-5.6-terra".to_string()];
        let changed = install_relay_for_launch(temp.path(), &relay, "test", &terra, None, true)
            .expect("changed catalog");
        assert!(changed.client_restart_required);
    }

    #[test]
    fn failed_group_launch_preserves_active_group_and_launch_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(temp.path().join("config.json"));
        store
            .update(|config| {
                config.groups.insert(
                    "other".to_string(),
                    ProviderGroup {
                        id: "other".to_string(),
                        name: "Other".to_string(),
                        policy: GroupPolicy::Manual,
                        provider_order: Vec::new(),
                        provider_weights: Default::default(),
                        fallback_enabled: false,
                        priority_failback_interval_seconds: 0,
                        priority_failback_revision: 0,
                        priority_failback_target_provider_id: None,
                    },
                );
                Ok(())
            })
            .expect("seed config");
        let invalid_codex_dir = temp.path().join("not-a-directory");
        fs::write(&invalid_codex_dir, b"file").expect("invalid codex dir");
        let daemon = CompanionDaemon::new(store.clone());

        assert!(daemon
            .launch_group("other", Some(invalid_codex_dir))
            .is_err());

        let config = store.load().expect("load config");
        assert_eq!(config.relay.active_group_id, DEFAULT_GROUP_ID);
        assert_eq!(config.app.last_codex_launch_mode, None);
        assert_eq!(config.app.last_codex_target_provider_id, None);
    }

    #[test]
    fn failed_provider_relay_launch_preserves_group_and_health() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(temp.path().join("config.json"));
        let provider = provider(ProviderKind::OpenAiCompatible, None);
        store
            .update(|config| {
                config
                    .providers
                    .insert(provider.id.clone(), provider.clone());
                config.health.insert(
                    provider.id.clone(),
                    ProviderHealth {
                        status: HealthStatusKind::AuthFailed,
                        ..ProviderHealth::default()
                    },
                );
                Ok(())
            })
            .expect("seed config");
        let invalid_codex_dir = temp.path().join("not-a-directory");
        fs::write(&invalid_codex_dir, b"file").expect("invalid codex dir");
        let daemon = CompanionDaemon::new(store.clone());

        assert!(daemon
            .launch_provider_with_mode(
                &provider.id,
                Some(invalid_codex_dir),
                ProviderLaunchMode::Relay,
            )
            .is_err());

        let config = store.load().expect("load config");
        assert_eq!(config.relay.active_group_id, DEFAULT_GROUP_ID);
        assert!(!config
            .groups
            .contains_key(&single_provider_group_id(&provider)));
        assert_eq!(
            config.health.get(&provider.id).map(|health| &health.status),
            Some(&HealthStatusKind::AuthFailed)
        );
        assert_eq!(config.app.last_codex_launch_mode, None);
    }

    #[test]
    fn provider_relay_commit_rejects_a_provider_removed_after_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(temp.path().join("config.json"));
        let provider = provider(ProviderKind::OpenAiCompatible, None);
        store
            .update(|config| {
                config
                    .providers
                    .insert(provider.id.clone(), provider.clone());
                Ok(())
            })
            .expect("seed provider");
        let expected_relay_base_url = store.load().expect("config").relay.base_url();
        let daemon = CompanionDaemon::new(store.clone());
        store
            .update(|config| {
                config.providers.remove(&provider.id);
                Ok(())
            })
            .expect("remove provider");

        assert!(daemon
            .commit_provider_relay_launch(&provider.id, &expected_relay_base_url)
            .is_err());

        let config = store.load().expect("load config");
        assert_eq!(config.relay.active_group_id, DEFAULT_GROUP_ID);
        assert!(!config
            .groups
            .contains_key(&single_provider_group_id(&provider)));
        assert_eq!(config.app.last_codex_launch_mode, None);
    }

    #[test]
    fn provider_relay_commit_rejects_a_changed_relay_address() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(temp.path().join("config.json"));
        let provider = provider(ProviderKind::OpenAiCompatible, None);
        store
            .update(|config| {
                config
                    .providers
                    .insert(provider.id.clone(), provider.clone());
                Ok(())
            })
            .expect("seed provider");
        let expected_relay_base_url = store.load().expect("config").relay.base_url();
        store
            .update(|config| {
                config.relay.port = config.relay.port.saturating_add(1);
                Ok(())
            })
            .expect("change relay address");
        let daemon = CompanionDaemon::new(store.clone());

        assert!(daemon
            .commit_provider_relay_launch(&provider.id, &expected_relay_base_url)
            .is_err());

        let config = store.load().expect("load config");
        assert!(!config
            .groups
            .contains_key(&single_provider_group_id(&provider)));
        assert_eq!(config.relay.active_group_id, DEFAULT_GROUP_ID);
        assert_eq!(config.app.last_codex_launch_mode, None);
    }

    #[test]
    fn direct_provider_commit_rejects_a_changed_provider() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ConfigStore::new(temp.path().join("config.json"));
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            Some("env:CODEX_COMPANION_TEST_KEY"),
        );
        store
            .update(|config| {
                config
                    .providers
                    .insert(provider.id.clone(), provider.clone());
                Ok(())
            })
            .expect("seed provider");
        store
            .update(|config| {
                config
                    .providers
                    .get_mut(&provider.id)
                    .expect("provider")
                    .base_url = "https://changed.example.com/v1".to_string();
                Ok(())
            })
            .expect("change provider");
        let daemon = CompanionDaemon::new(store.clone());

        assert!(daemon
            .commit_direct_provider_launch(&provider, false)
            .is_err());

        let config = store.load().expect("load config");
        assert_eq!(config.app.last_codex_launch_mode, None);
        assert_eq!(config.app.last_codex_target_provider_id, None);
    }

    #[cfg(unix)]
    #[test]
    fn companion_commit_failure_restores_codex_install_state() {
        use std::os::fd::AsRawFd;

        let temp = tempfile::tempdir().expect("tempdir");
        let official_auth_path = temp.path().join("official-auth.json");
        fs::write(
            &official_auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "official-access",
                    "refresh_token": "official-refresh"
                }
            })
            .to_string(),
        )
        .expect("official auth");
        let official_auth_ref = format!("file:{}", official_auth_path.display());
        let mut official = provider(ProviderKind::OfficialCodex, Some(&official_auth_ref));
        official.id = "official".to_string();
        let mut companion = codex_companion_core::CompanionConfig::default();
        companion
            .providers
            .insert(official.id.clone(), official.clone());
        let companion_config = temp.path().join("companion-config.json");
        fs::write(
            &companion_config,
            serde_json::to_string_pretty(&companion).expect("serialize config"),
        )
        .expect("write companion config");
        let companion_file = fs::File::open(&companion_config).expect("open companion config");
        let store = ConfigStore::new(PathBuf::from(format!(
            "/dev/fd/{}",
            companion_file.as_raw_fd()
        )));

        let codex_dir = temp.path().join("codex");
        fs::create_dir_all(&codex_dir).expect("codex dir");
        let original_config = concat!(
            "model_provider = \"openai\"\n\n",
            "[model_providers.openai]\n",
            "name = \"OpenAI\"\n",
            "base_url = \"https://api.openai.com/v1\"\n"
        );
        fs::write(codex_dir.join("config.toml"), original_config).expect("codex config");
        let original_auth = r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-before-relay"}"#;
        fs::write(codex_dir.join("auth.json"), original_auth).expect("codex auth");

        let daemon = CompanionDaemon::new(store);
        let error = daemon
            .launch_group(DEFAULT_GROUP_ID, Some(codex_dir.clone()))
            .expect_err("companion commit must fail");

        assert!(
            error.to_string().contains("Codex 配置已自动恢复"),
            "unexpected error: {error}"
        );
        assert_eq!(
            fs::read_to_string(codex_dir.join("config.toml")).expect("restored config"),
            original_config
        );
        assert_eq!(
            fs::read_to_string(codex_dir.join("auth.json")).expect("restored auth"),
            original_auth
        );
        assert!(!companion_model_catalog_path(&codex_dir).exists());
        assert!(!codex_dir
            .join("backups/codex-companion/managed-state.json")
            .exists());
    }

    #[cfg(unix)]
    #[test]
    fn direct_launch_commit_failure_restores_codex_install_state() {
        use std::os::fd::AsRawFd;

        let temp = tempfile::tempdir().expect("tempdir");
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            Some("env:CODEX_COMPANION_TEST_KEY"),
        );
        let mut companion = codex_companion_core::CompanionConfig::default();
        companion
            .providers
            .insert(provider.id.clone(), provider.clone());
        let companion_config = temp.path().join("companion-config.json");
        fs::write(
            &companion_config,
            serde_json::to_string_pretty(&companion).expect("serialize config"),
        )
        .expect("write companion config");
        let companion_file = fs::File::open(&companion_config).expect("open companion config");
        let store = ConfigStore::new(PathBuf::from(format!(
            "/dev/fd/{}",
            companion_file.as_raw_fd()
        )));

        let codex_dir = temp.path().join("codex");
        fs::create_dir_all(&codex_dir).expect("codex dir");
        let original_config = "model_provider = \"openai\"\n";
        fs::write(codex_dir.join("config.toml"), original_config).expect("codex config");

        let daemon = CompanionDaemon::new(store);
        let error = daemon
            .launch_provider_with_mode(
                &provider.id,
                Some(codex_dir.clone()),
                ProviderLaunchMode::Direct,
            )
            .expect_err("companion commit must fail");

        assert!(
            error.to_string().contains("Codex 配置已自动恢复"),
            "unexpected error: {error}"
        );
        assert_eq!(
            fs::read_to_string(codex_dir.join("config.toml")).expect("restored config"),
            original_config
        );
        assert!(!codex_dir
            .join("backups/codex-companion/managed-state.json")
            .exists());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_command_quotes_working_directory_and_resume_session_id() {
        let request = CliLaunchRequest {
            codex_dir: None,
            working_directory: PathBuf::from("/tmp/Client's project"),
            fallback_working_directories: Vec::new(),
            terminal: TerminalKind::Shell,
            resume_session_id: Some("session'; touch /tmp/unexpected #".to_string()),
        };

        assert_eq!(
            cli_shell_command(&request),
            "cd '/tmp/Client'\\''s project' && codex resume 'session'\\''; touch /tmp/unexpected #'"
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn cli_command_ignores_an_empty_resume_session_id() {
        let request = CliLaunchRequest {
            codex_dir: None,
            working_directory: PathBuf::from("/tmp/project with spaces"),
            fallback_working_directories: Vec::new(),
            terminal: TerminalKind::Shell,
            resume_session_id: Some("   ".to_string()),
        };

        assert_eq!(
            cli_shell_command(&request),
            "cd '/tmp/project with spaces' && codex"
        );
    }

    #[test]
    fn cli_launch_uses_the_first_available_fallback_directory() {
        let temp = tempfile::tempdir().expect("temp");
        let fallback = temp.path().join("fallback");
        std::fs::create_dir_all(&fallback).expect("fallback directory");
        let request = CliLaunchRequest {
            codex_dir: None,
            working_directory: temp.path().join("missing"),
            fallback_working_directories: vec![temp.path().join("also-missing"), fallback.clone()],
            terminal: TerminalKind::Shell,
            resume_session_id: Some("session-a".to_string()),
        };

        assert_eq!(
            resolve_working_directory(&request).expect("resolved"),
            fallback
        );
    }
}

fn append_model_settings_warnings(
    status: &mut CodexInstallStatus,
    report: &codex_companion_state::CodexSettingsApplyReport,
) {
    for warning in &report.warnings {
        status.message.push_str("；");
        status.message.push_str(warning);
    }
}

fn launch_proxy_fingerprint(environment: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(environment).unwrap_or_default())
    )
}
fn launch_proxy_changed(
    store: &codex_companion_core::ConfigStore,
    environment: &[(String, String)],
) -> bool {
    let path = store.data_dir().join("last-client-proxy-fingerprint");
    match fs::read_to_string(path) {
        Ok(previous) => previous != launch_proxy_fingerprint(environment),
        Err(_) => codex_companion_core::runtime_preferences::read(store)
            .is_ok_and(|p| !p.account_proxies.is_empty()),
    }
}
fn record_launch_proxy(
    store: &codex_companion_core::ConfigStore,
    environment: &[(String, String)],
    launch: CodexProcessLaunch,
) {
    if launch.succeeded || matches!(launch.action, CodexProcessAction::None) {
        let _ = codex_companion_core::atomic_write_private_file(
            &store.data_dir().join("last-client-proxy-fingerprint"),
            launch_proxy_fingerprint(environment).as_bytes(),
        );
    }
}
