//! Build native credentials without mutating a local profile or keychain.
use super::*;
pub fn remote_auth_payload(provider: &ProviderConfig) -> Result<Value> {
    match resolve_direct_auth(provider)? {
        DirectAuthMaterial::CodexOAuth(value) | DirectAuthMaterial::OfficialPat(value) => Ok(value),
        DirectAuthMaterial::ApiKey(key) => {
            Ok(serde_json::json!({"auth_mode":"apikey","OPENAI_API_KEY":key}))
        }
        DirectAuthMaterial::EnvKey(name) => std::env::var(&name)
            .ok()
            .filter(|v| !v.is_empty())
            .map(|key| serde_json::json!({"auth_mode":"apikey","OPENAI_API_KEY":key}))
            .ok_or_else(|| CompanionError::InvalidConfig("环境变量中没有可同步的 API Key".into())),
        DirectAuthMaterial::None => {
            Err(CompanionError::InvalidConfig("账号没有可同步的凭据".into()))
        }
    }
}
