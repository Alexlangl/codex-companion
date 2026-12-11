mod azure;
pub use azure::{
    authorize_provider_request, provider_uses_azure_api_key, validate_azure_api_base_url,
};
mod account_policy;
mod auth;
pub use account_policy::*;
mod codex_settings;
mod constants;
pub use codex_settings::*;
mod diagnostics;
mod error;
mod events;
mod http_client;
mod model_capabilities;
pub use model_capabilities::{
    apply_codex_compaction_metadata, derived_auto_compact_token_limit, known_codex_context_limits,
    known_codex_ultra_model, repair_codex_context_metadata, repair_codex_model_metadata,
    AUTO_COMPACT_RATIO_PERCENT, CODEX_CLIENT_COMP_HASH,
};
mod paths;
mod private_file;
mod provider_url;
pub mod quota_observation;
pub mod runtime_preferences;
mod store;
mod types;

pub use auth::{
    official_access_token_from_auth_json, official_auth_mode_from_account,
    official_auth_mode_from_auth_json, parse_official_auth_mode, provider_direct_auth_ref,
    provider_relay_auth_ref, OfficialAuthMode, COMPANION_OFFICIAL_AUTH_MODE_FIELD,
};
pub use constants::*;
pub use diagnostics::*;
pub use error::{CompanionError, Result};
pub use events::now_event;
pub use http_client::desktop_proxy_environment;
pub use http_client::http_client_builder;
pub use paths::{
    account_coordination_dir, default_codex_dir, default_config_path, default_data_dir,
};
pub use private_file::atomic_write_private_file;
pub use provider_url::{
    provider_api_base_url, provider_base_url_is_endpoint, provider_endpoint_is_chat_completions,
};
pub use store::{ensure_default_group, ConfigStore};
pub use types::*;

mod usage_attribution;
pub use usage_attribution::{
    apply_usage_attribution, record_request_billing_finish, record_request_billing_start,
    record_usage_attribution,
};
