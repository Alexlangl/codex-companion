mod api_service;
pub mod codex_tools;
mod diagnostics;
mod groups;
mod guardian;
mod health_loop;
mod launch;
mod models;
mod process_io;
mod providers;
mod repair;
mod runtime;
mod runtime_settings;
mod sessions;
mod ssh;
mod status;

pub use launch::{provider_auto_prefers_relay, provider_can_direct_connect};
pub use runtime::CompanionDaemon;

pub use runtime_settings::ProxyExitProbe;
pub use ssh::{SshSyncHistory, SshSyncPreview};
