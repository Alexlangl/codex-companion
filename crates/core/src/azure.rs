use crate::{CompanionError, ProviderConfig, ProviderKind, Result};

/// Azure v1 accepts resource-specific deployment names as `model`.
/// This profile is explicit: an Azure-looking hostname alone never changes auth.
pub fn provider_uses_azure_api_key(provider: &ProviderConfig) -> bool {
    provider.kind != ProviderKind::OfficialCodex
        && provider
            .account
            .as_ref()
            .and_then(|account| account.auth_mode.as_deref())
            == Some("azure_api_key")
        && validate_azure_api_base_url(&provider.base_url).is_ok()
}

/// Select the configured account's authentication, never an inbound client key.
pub fn authorize_provider_request(
    provider: &ProviderConfig,
    request: reqwest::RequestBuilder,
    token: Option<&str>,
) -> reqwest::RequestBuilder {
    match token {
        Some(token) if provider_uses_azure_api_key(provider) => request.header("api-key", token),
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

pub fn validate_azure_api_base_url(value: &str) -> Result<()> {
    let valid = url::Url::parse(value).ok().is_some_and(|url| {
        let host = url.host_str().unwrap_or_default();
        let azure_host = [".openai.azure.com", ".services.ai.azure.com"]
            .iter()
            .any(|suffix| {
                host.strip_suffix(suffix).is_some_and(|prefix| {
                    !prefix.is_empty()
                        && prefix.split('.').all(|label| {
                            !label.is_empty()
                                && label.len() <= 63
                                && !label.starts_with('-')
                                && !label.ends_with('-')
                                && label
                                    .bytes()
                                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                        })
                })
            });
        url.scheme() == "https"
            && azure_host
            && url.username().is_empty()
            && url.password().is_none()
            && url.port_or_known_default() == Some(443)
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(
                url.path().trim_end_matches('/'),
                "/openai/v1" | "/openai/v1/responses"
            )
    });
    if valid {
        return Ok(());
    }
    Err(CompanionError::InvalidConfig("Azure API Key 模式需要 HTTPS Azure 资源地址（*.openai.azure.com 或 *.services.ai.azure.com），路径为 /openai/v1，不能包含账号、查询参数或非标准端口".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn azure_model_and_health_requests_use_only_the_configured_api_key() {
        let mut provider = ProviderConfig {
            id: "azure".into(),
            name: "Azure".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "https://fixture.openai.azure.com/openai/v1".into(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: Default::default(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: 60,
            account: Some(crate::ProviderAccountInfo {
                auth_mode: Some("azure_api_key".into()),
                ..Default::default()
            }),
        };
        let client = reqwest::Client::new();
        let build = |provider: &ProviderConfig| {
            authorize_provider_request(
                provider,
                client.get(format!("{}/models", provider.base_url)),
                Some("fixture-key"),
            )
            .build()
            .unwrap()
        };
        let request = build(&provider);
        assert_eq!(request.headers()["api-key"], "fixture-key");
        assert!(!request
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
        provider.account.as_mut().unwrap().auth_mode = None;
        let request = build(&provider);
        assert_eq!(
            request.headers()[reqwest::header::AUTHORIZATION],
            "Bearer fixture-key"
        );
        assert!(!request.headers().contains_key("api-key"));
        provider.account.as_mut().unwrap().auth_mode = Some("azure_api_key".into());
        provider.base_url = "https://fixture.openai.azure.com.evil.test/openai/v1".into();
        assert!(!build(&provider).headers().contains_key("api-key"));
    }

    #[test]
    fn azure_profile_rejects_host_confusion_and_non_v1_endpoints() {
        for url in [
            "https://my.openai.azure.com/openai/v1",
            "https://my.services.ai.azure.com/openai/v1/responses",
        ] {
            assert!(validate_azure_api_base_url(url).is_ok(), "{url}");
        }
        for url in [
            "https://my.openai.azure.com.evil.test/openai/v1",
            "https://YOUR_RESOURCE_NAME.openai.azure.com/openai/v1",
            "https://-invalid.openai.azure.com/openai/v1",
            "https://invalid-.openai.azure.com/openai/v1",
            "https://openai.azure.com/openai/v1",
            "http://my.openai.azure.com/openai/v1",
            "https://user@my.openai.azure.com/openai/v1",
            "https://my.openai.azure.com:444/openai/v1",
            "https://my.openai.azure.com/openai?api-version=2025-04-01-preview",
            "https://my.openai.azure.com/openai/v1?key=foo",
            "https://my.openai.azure.com/v1",
        ] {
            assert!(validate_azure_api_base_url(url).is_err(), "{url}");
        }
    }
}
