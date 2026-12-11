use crate::auth::resolve_auth_token;
use crate::codex_oauth::ensure_codex_auth_snapshot_detailed_with_client;
use crate::http::read_response_bytes_limited;
use crate::types::ProviderUsageQueryTestInput;
use chrono::{DateTime, Local, Utc};
use codex_companion_core::{
    http_client_builder, redact_sensitive_text, CompanionError, ProviderAccountInfo,
    ProviderConfig, ProviderKind, ProviderQuotaWindow, ProviderUsageQueryTemplate, Result,
};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, REFERER, USER_AGENT};
use rquickjs::{Context, Function, Runtime};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::path::Path;
use url::{Host, Url};

const ACCOUNT_CHECK_URL: &str = "https://chatgpt.com/backend-api/accounts/check/v4-2023-04-27";
const LEGACY_ACCOUNT_CHECK_URL: &str = "https://chatgpt.com/backend-api/wham/accounts/check";
const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CHATGPT_WEB_REFERER: &str = "https://chatgpt.com/";
const CHATGPT_WEB_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";
// Keep quota requests on the same client contract as the current Cockpit
// implementation. Subscription profile requests intentionally keep their web
// contract below.
const CODEX_ORIGINATOR: &str = "Codex Desktop";
const DEFAULT_USAGE_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DEFAULT_USAGE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const USAGE_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;
const RESPONSE_ERROR_DETAIL_MAX_CHARS: usize = 512;

#[derive(Debug, Clone, Default)]
struct AccountProfile {
    name: Option<String>,
    structure: Option<String>,
    account_id: Option<String>,
    plan_type: Option<String>,
    subscription_active_until: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageResponse {
    #[serde(rename = "plan_type")]
    plan_type: Option<String>,
    #[serde(rename = "rate_limit")]
    rate_limit: Option<RateLimitInfo>,
    #[serde(rename = "code_review_rate_limit")]
    _code_review_rate_limit: Option<RateLimitInfo>,
    #[serde(
        rename = "additional_rate_limits",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    additional_rate_limits: Vec<AdditionalRateLimit>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct AdditionalRateLimit {
    #[serde(rename = "limit_name")]
    limit_name: Option<String>,
    #[serde(rename = "metered_feature")]
    metered_feature: Option<String>,
    #[serde(rename = "rate_limit")]
    rate_limit: Option<RateLimitInfo>,
}

#[derive(Debug, Deserialize)]
struct RateLimitInfo {
    allowed: Option<bool>,
    #[serde(rename = "limit_reached")]
    limit_reached: Option<bool>,
    #[serde(rename = "primary_window")]
    primary_window: Option<WindowInfo>,
    #[serde(rename = "secondary_window")]
    secondary_window: Option<WindowInfo>,
}

#[derive(Debug, Deserialize)]
struct WindowInfo {
    #[serde(rename = "used_percent")]
    used_percent: Option<f64>,
    #[serde(rename = "limit_window_seconds")]
    limit_window_seconds: Option<i64>,
    #[serde(rename = "reset_after_seconds")]
    reset_after_seconds: Option<i64>,
    #[serde(rename = "reset_at")]
    reset_at: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct OfficialAccountRefreshError {
    pub status: Option<u16>,
    pub message: String,
    pub retry_after_seconds: Option<u64>,
}
impl From<CompanionError> for OfficialAccountRefreshError {
    fn from(error: CompanionError) -> Self {
        Self {
            status: None,
            message: error.to_string(),
            retry_after_seconds: None,
        }
    }
}

impl From<String> for OfficialAccountRefreshError {
    fn from(message: String) -> Self {
        Self {
            status: None,
            message,
            retry_after_seconds: None,
        }
    }
}

pub async fn refresh_official_codex_account(
    provider: &ProviderConfig,
) -> Result<ProviderAccountInfo> {
    refresh_official_codex_account_detailed(provider, None)
        .await
        .map_err(|error| CompanionError::InvalidConfig(error.message))
}

pub(crate) async fn refresh_official_codex_account_detailed(
    provider: &ProviderConfig,
    client_version: Option<&str>,
) -> std::result::Result<ProviderAccountInfo, OfficialAccountRefreshError> {
    refresh_official_codex_account_with_builder(provider, client_version, http_client_builder())
        .await
}
pub(crate) async fn refresh_official_codex_account_with_builder(
    provider: &ProviderConfig,
    client_version: Option<&str>,
    builder: reqwest::ClientBuilder,
) -> std::result::Result<ProviderAccountInfo, OfficialAccountRefreshError> {
    if provider.kind != ProviderKind::OfficialCodex {
        return Err(CompanionError::InvalidConfig(format!(
            "provider {} 不是 Codex 官方账号",
            provider.id
        ))
        .into());
    }

    let client = builder
        .timeout(DEFAULT_USAGE_HTTP_TIMEOUT)
        .connect_timeout(DEFAULT_USAGE_CONNECT_TIMEOUT)
        .build()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("创建 Codex 额度客户端失败: {source}"))
        })?;
    let auth = ensure_codex_auth_snapshot_detailed_with_client(provider, &client)
        .await
        .map_err(|error| OfficialAccountRefreshError {
            status: error.status,
            message: error.message,
            retry_after_seconds: error.retry_after_seconds,
        })?;
    let auth_account_id = auth.account_id.as_deref().and_then(normalize_optional);
    let account_id = preferred_official_account_id(provider, auth.account_id.as_deref());
    let mut account = provider.account.clone().unwrap_or_default();
    if account.email.is_none() {
        account.email = auth.email.clone();
    }
    if account.display_name.is_none() {
        account.display_name = auth.name.clone().or_else(|| auth.email.clone());
    }
    if let Some(auth_account_id) = auth_account_id {
        account.account_id = Some(auth_account_id);
    } else if account.account_id.is_none() {
        account.account_id = account_id.clone();
    }
    if account.subscription_type.is_none() {
        account.subscription_type = auth
            .plan_type
            .clone()
            .map(|value| value.to_ascii_uppercase());
    }

    let mut headers = codex_headers(&auth.access_token, account.account_id.as_deref())
        .map_err(CompanionError::InvalidConfig)?;
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&crate::codex_identity::quota_user_agent(client_version))
            .map_err(|e| CompanionError::InvalidConfig(e.to_string()))?,
    );
    let usage = fetch_usage_once(&client, headers, USAGE_URL).await?;
    let profile_result =
        fetch_account_profile(&client, &auth.access_token, account_id.as_deref()).await;
    if let Err(error) = &profile_result {
        if matches!(error.status, Some(401 | 429))
            || codex_companion_health::classify_failure(error.status, &error.message).kind
                == codex_companion_core::HealthFailureKind::AuthFailed
        {
            return Err(profile_result.unwrap_err());
        }
    }
    if let Ok(profile) = profile_result {
        if let Some(account_id) = profile.account_id {
            account.account_id = Some(account_id);
        }
        if let Some(name) = profile.name {
            account.team_name = Some(name.clone());
            if account.display_name.is_none() {
                account.display_name = Some(name);
            }
        }
        if let Some(structure) = profile.structure {
            account.subscription_status = Some(structure);
        }
        if let Some(plan_type) = profile.plan_type {
            account.subscription_type = Some(plan_type.to_ascii_uppercase());
        }
        if let Some(subscription_active_until) = profile.subscription_active_until {
            account.valid_until = Some(subscription_active_until);
        }
    }

    apply_usage_to_account(&mut account, usage);
    account.last_refresh_at = Some(Utc::now().to_rfc3339());
    Ok(account)
}

fn preferred_official_account_id(
    provider: &ProviderConfig,
    auth_account_id: Option<&str>,
) -> Option<String> {
    auth_account_id.and_then(normalize_optional).or_else(|| {
        provider
            .account
            .as_ref()
            .and_then(|account| account.account_id.as_deref())
            .and_then(normalize_optional)
    })
}

pub async fn refresh_api_key_usage(
    provider: &ProviderConfig,
    data_dir: &Path,
) -> Result<ProviderAccountInfo> {
    let mut account = provider.account.clone().unwrap_or_default();
    account.display_name = account.display_name.or_else(|| Some(provider.name.clone()));
    account.subscription_type = account
        .subscription_type
        .or_else(|| Some("API Key".to_string()));
    account.subscription_status = Some("连接正常".to_string());

    let query = account.usage_query.clone().or_else(|| {
        Url::parse(provider.base_url.trim())
            .ok()
            .filter(api88_host)
            .map(|_| codex_companion_core::ProviderUsageQuery {
                template: ProviderUsageQueryTemplate::Api88,
                base_url: provider.base_url.clone(),
                script: String::new(),
                timeout_seconds: 15,
            })
    });
    if let Some(query) = query {
        let client = codex_companion_core::runtime_preferences::provider_http_client_builder(
            &codex_companion_core::ConfigStore::new(data_dir.join("config.json")),
            &provider.id,
        )?
        .timeout(std::time::Duration::from_secs(
            query.timeout_seconds.clamp(2, 30),
        ))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("创建余量查询客户端失败: {source}"))
        })?;
        let mut credentials = load_usage_query_credentials(data_dir, &provider.id)?;
        if credentials.api_key.as_deref().is_none_or(str::is_empty) {
            credentials.api_key = resolve_auth_token(provider);
        }
        let relay = codex_companion_core::ConfigStore::new(data_dir.join("config.json"))
            .load()?
            .relay;
        let value =
            fetch_configured_usage_with_relay(&client, &query, &credentials, Some(&relay)).await?;
        apply_configured_usage_to_account(&mut account, &value)?;
        account.last_refresh_at = Some(Utc::now().to_rfc3339());
        return Ok(account);
    }

    let token = resolve_auth_token(provider).ok_or_else(|| {
        CompanionError::InvalidConfig(format!("provider {} 缺少 API key", provider.id))
    })?;
    let client = codex_companion_core::runtime_preferences::provider_http_client_builder(
        &codex_companion_core::ConfigStore::new(data_dir.join("config.json")),
        &provider.id,
    )?
    .timeout(DEFAULT_USAGE_HTTP_TIMEOUT)
    .connect_timeout(DEFAULT_USAGE_CONNECT_TIMEOUT)
    .build()
    .map_err(|source| CompanionError::InvalidConfig(format!("创建余量查询客户端失败: {source}")))?;
    let mut last_error = None;
    for usage_url in api_usage_endpoints(&provider.base_url) {
        match fetch_api_usage(&client, &usage_url, &token).await {
            Ok(value) => {
                apply_api_key_usage_to_account(&mut account, &value);
                account.last_refresh_at = Some(Utc::now().to_rfc3339());
                return Ok(account);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(CompanionError::InvalidConfig(match last_error {
        Some(error) => format!("余量接口不可用：{error}"),
        None => "该 provider 未声明余量接口".to_string(),
    }))
}

#[derive(Debug, Default, Deserialize)]
struct UsageQueryCredentials {
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
}

fn load_usage_query_credentials(
    data_dir: &Path,
    provider_id: &str,
) -> Result<UsageQueryCredentials> {
    let path = data_dir
        .join("auth")
        .join("usage-queries")
        .join(format!("{provider_id}.json"));
    let text =
        std::fs::read_to_string(&path).map_err(|source| CompanionError::io(&path, source))?;
    let credentials = serde_json::from_str::<UsageQueryCredentials>(&text).map_err(|source| {
        CompanionError::InvalidConfig(format!("余量查询凭据格式无效: {source}"))
    })?;
    Ok(credentials)
}

#[derive(Debug, Deserialize)]
struct UsageScriptRequest {
    url: String,
    method: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body: Option<String>,
}

const USAGE_SCRIPT_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
const USAGE_SCRIPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
pub fn usage_query_preset(template: ProviderUsageQueryTemplate) -> String {
    match template {
        ProviderUsageQueryTemplate::Api88 => String::new(),
        ProviderUsageQueryTemplate::General | ProviderUsageQueryTemplate::Custom => r#"({
  request: {
    url: "{{baseUrl}}/user/balance",
    method: "GET",
    headers: {
      "Authorization": "Bearer {{apiKey}}"
    }
  },
  extractor: function (response) {
    return {
      isValid: response.is_active !== false,
      remaining: response.balance,
      unit: response.unit || "USD"
    };
  }
})"#
        .to_string(),
        ProviderUsageQueryTemplate::NewApi => r#"({
  request: {
    url: "{{baseUrl}}/api/user/self",
    method: "GET",
    headers: {
      "Content-Type": "application/json",
      "Authorization": "Bearer {{accessToken}}",
      "New-Api-User": "{{userId}}"
    }
  },
  extractor: function (response) {
    if (response.success && response.data) {
      return {
        planName: response.data.group || "默认套餐",
        remaining: response.data.quota / 500000,
        used: response.data.used_quota / 500000,
        total: (response.data.quota + response.data.used_quota) / 500000,
        unit: "USD"
      };
    }
    return {
      isValid: false,
      invalidMessage: response.message || "查询失败"
    };
  }
})"#
        .to_string(),
        ProviderUsageQueryTemplate::OpenRouter => r#"({
  request: {
    url: "{{baseUrl}}/api/v1/credits",
    method: "GET",
    headers: {
      "Authorization": "Bearer {{apiKey}}"
    }
  },
  extractor: function (response) {
    var data = response.data || response;
    var total = data.total_credits;
    var used = data.total_usage || 0;
    return {
      remaining: total == null ? null : Math.max(total - used, 0),
      used: used,
      total: total,
      unit: "USD",
      planName: "OpenRouter"
    };
  }
})"#
        .to_string(),
    }
}

#[cfg(test)]
async fn fetch_configured_usage(
    client: &reqwest::Client,
    query: &codex_companion_core::ProviderUsageQuery,
    credentials: &UsageQueryCredentials,
) -> Result<serde_json::Value> {
    fetch_configured_usage_with_relay(client, query, credentials, None).await
}

async fn fetch_configured_usage_with_relay(
    client: &reqwest::Client,
    query: &codex_companion_core::ProviderUsageQuery,
    credentials: &UsageQueryCredentials,
    relay: Option<&codex_companion_core::RelayConfig>,
) -> Result<serde_json::Value> {
    if query.template == ProviderUsageQueryTemplate::Api88 {
        return fetch_api88_usage(client, query, credentials).await;
    }
    let script = if query.script.trim().is_empty() {
        usage_query_preset(query.template)
    } else {
        query.script.clone()
    };
    let (request_sender, request_receiver) = tokio::sync::oneshot::channel();
    let (response_sender, response_receiver) = tokio::sync::oneshot::channel::<String>();
    let worker = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
        let runtime = script_runtime()?;
        let started = std::time::Instant::now();
        let deadline = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            USAGE_SCRIPT_TIMEOUT.as_millis() as u64,
        ));
        let interrupt_deadline = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            started.elapsed().as_millis() as u64
                > interrupt_deadline.load(std::sync::atomic::Ordering::Relaxed)
        })));
        let context = Context::full(&runtime)
            .map_err(|e| CompanionError::InvalidConfig(format!("创建余额脚本上下文失败: {e}")))?;
        context.with(|ctx| {
            let error = |e: rquickjs::Error| {
                CompanionError::InvalidConfig(format!("执行余额查询脚本失败: {e}"))
            };
            let config: rquickjs::Object = ctx.eval(script).map_err(error)?;
            let request: rquickjs::Object = config.get("request").map_err(error)?;
            let serialized = ctx
                .json_stringify(request)
                .map_err(error)?
                .ok_or_else(|| CompanionError::InvalidConfig("余额查询 request 为空".into()))?
                .to_string()
                .map_err(error)?;
            let request: UsageScriptRequest = serde_json::from_str(&serialized).map_err(|e| {
                CompanionError::InvalidConfig(format!("余额查询 request 格式无效: {e}"))
            })?;
            request_sender
                .send(request)
                .map_err(|_| CompanionError::InvalidConfig("余额查询已取消".into()))?;
            let response = response_receiver
                .blocking_recv()
                .map_err(|_| CompanionError::InvalidConfig("余额查询已取消".into()))?;
            deadline.store(
                started.elapsed().as_millis() as u64 + USAGE_SCRIPT_TIMEOUT.as_millis() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            let extractor: Function = config.get("extractor").map_err(error)?;
            let response = ctx.json_parse(response).map_err(error)?;
            let value: rquickjs::Value = extractor.call((response,)).map_err(error)?;
            let result = ctx
                .json_stringify(value)
                .map_err(error)?
                .ok_or_else(|| CompanionError::InvalidConfig("余额查询结果为空".into()))?
                .to_string()
                .map_err(error)?;
            serde_json::from_str(&result)
                .map_err(|e| CompanionError::InvalidConfig(format!("余额查询结果格式无效: {e}")))
        })
    });
    let request = match request_receiver.await {
        Ok(request) => request,
        Err(_) => {
            return worker
                .await
                .map_err(|e| CompanionError::InvalidConfig(format!("余额脚本任务失败: {e}")))?
        }
    };
    let request = replace_usage_request_variables(request, query, credentials);
    validate_usage_request_url(&request.url, &query.base_url, query.template)?;
    if relay.is_some_and(|relay| usage_request_targets_relay(&request.url, relay)) {
        return Err(CompanionError::InvalidConfig(
            "余额查询不能请求 Companion 自己的转发端口".into(),
        ));
    }
    let method = request.method.parse::<reqwest::Method>().map_err(|_| {
        CompanionError::InvalidConfig(format!("余额查询不支持请求方法 {}", request.method))
    })?;
    if matches!(method, reqwest::Method::CONNECT | reqwest::Method::TRACE) {
        return Err(CompanionError::InvalidConfig(format!(
            "余额查询不支持请求方法 {method}"
        )));
    }
    let mut outgoing = client.request(method, &request.url);
    for (name, value) in request.headers {
        outgoing = outgoing.header(name, value);
    }
    if let Some(body) = request.body {
        outgoing = outgoing.body(body);
    }
    let response = outgoing.send().await.map_err(|source| {
        CompanionError::InvalidConfig(format!("余额查询网络请求失败: {source}"))
    })?;
    let status = response.status();
    let body = read_response_bytes_limited(response, USAGE_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("读取余额查询响应失败: {source}"))
        })?;
    if !status.is_success() {
        return Err(CompanionError::InvalidConfig(format!(
            "余额查询接口返回 {status} [body_len:{}]",
            body.len()
        )));
    }
    let response_value = serde_json::from_slice::<serde_json::Value>(&body).map_err(|source| {
        CompanionError::InvalidConfig(format!("解析余额查询响应失败: {source}"))
    })?;
    response_sender
        .send(response_value.to_string())
        .map_err(|_| CompanionError::InvalidConfig("余额脚本任务已结束".into()))?;
    worker
        .await
        .map_err(|e| CompanionError::InvalidConfig(format!("余额脚本任务失败: {e}")))?
}

fn api88_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        ["88api.ai", "88api.net"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    })
}

pub(crate) fn api88_usage_url(base: &str) -> Result<Url> {
    let base = Url::parse(base.trim())
        .map_err(|_| CompanionError::InvalidConfig("88API Base URL 无效".into()))?;
    if base.scheme() != "https"
        || !api88_host(&base)
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(CompanionError::InvalidConfig(
            "88API 查询只允许不含凭据的 HTTPS 88api.ai、88api.net 或其子域名".into(),
        ));
    }
    base.join("/api/usage/token/")
        .map_err(|_| CompanionError::InvalidConfig("88API 查询地址无效".into()))
}

async fn fetch_api88_usage(
    client: &reqwest::Client,
    query: &codex_companion_core::ProviderUsageQuery,
    credentials: &UsageQueryCredentials,
) -> Result<serde_json::Value> {
    // Validate before constructing a credential-bearing request. This template
    // never executes user scripts or follows an endpoint supplied by the response.
    let url = api88_usage_url(&query.base_url)?;
    let key = credentials
        .api_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| CompanionError::InvalidConfig("88API 查询缺少推理 API Key".into()))?;
    let response = client
        .get(url)
        .bearer_auth(key)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| CompanionError::InvalidConfig(format!("88API 余额查询失败：{error}")))?;
    let status = response.status();
    let bytes = read_response_bytes_limited(response, USAGE_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|error| {
            CompanionError::InvalidConfig(format!("88API 余额响应读取失败：{error}"))
        })?;
    if !status.is_success() {
        return Err(CompanionError::InvalidConfig(format!(
            "88API 余额接口返回 {status}"
        )));
    }
    let value = serde_json::from_slice(&bytes)
        .map_err(|_| CompanionError::InvalidConfig("88API 余额响应不是有效 JSON".into()))?;
    extract_api88_usage(&value)
}

fn api88_amount(value: &serde_json::Value, field: &str) -> Option<f64> {
    let value = value.get(field)?;
    let number = value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse::<f64>().ok())?
        / 500_000.0;
    number.is_finite().then_some(number)
}

fn extract_api88_usage(body: &serde_json::Value) -> Result<serde_json::Value> {
    let data = body
        .get("data")
        .filter(|data| {
            body.get("code").and_then(serde_json::Value::as_bool) == Some(true) && data.is_object()
        })
        .ok_or_else(|| {
            CompanionError::InvalidConfig("88API 未返回成功的余额数据，请检查 API Key 权限".into())
        })?;
    let wallet = match data.get("user_quota").filter(|value| !value.is_null()) {
        Some(wallet) => Some(
            api88_amount(wallet, "total_available")
                .ok_or_else(|| CompanionError::InvalidConfig("88API 钱包余额缺失或无效".into()))?,
        ),
        None => None,
    };
    let limited = data
        .get("unlimited_quota")
        .and_then(serde_json::Value::as_bool)
        == Some(false);
    let (key_remaining, key_used, key_total) = if limited {
        (
            api88_amount(data, "total_available"),
            api88_amount(data, "total_used"),
            api88_amount(data, "total_granted"),
        )
    } else {
        (None, None, None)
    };
    if wallet.is_none() && !limited {
        return Err(CompanionError::InvalidConfig(
            "请在 88API 控制台为此 Key 开启「允许查询用户额度」，以显示钱包余额".into(),
        ));
    }
    if wallet.is_none() && key_remaining.is_none() && key_used.is_none() && key_total.is_none() {
        return Err(CompanionError::InvalidConfig(
            "88API Key 限额缺失或无效".into(),
        ));
    }
    let mut labels = Vec::new();
    if let Some(wallet) = wallet {
        labels.push(format!("钱包 ¥{wallet:.4}"));
    }
    if limited {
        let number = |value: Option<f64>| {
            value
                .map(|value| format!("¥{value:.4}"))
                .unwrap_or_else(|| "未知".into())
        };
        labels.push(format!(
            "Key 剩余 {} / 总额度 {} · 已用 {}",
            number(key_remaining),
            number(key_total),
            number(key_used)
        ));
    }
    Ok(serde_json::json!({
        "planName":"88API", "unit":"CNY", "isValid":true,
        "remaining":wallet.or(key_remaining),
        "used":if wallet.is_some() {None} else {key_used},
        "total":if wallet.is_some() {None} else {key_total},
        "quotaLabel":labels.join("；"),
        "api88Key":if limited {Some(serde_json::json!({"remaining":key_remaining,"used":key_used,"total":key_total}))} else {None},
    }))
}

fn script_runtime() -> Result<Runtime> {
    let runtime = Runtime::new().map_err(|source| {
        CompanionError::InvalidConfig(format!("创建余额查询脚本运行时失败: {source}"))
    })?;
    runtime.set_memory_limit(USAGE_SCRIPT_MEMORY_LIMIT_BYTES);
    runtime.set_max_stack_size(256 * 1024);
    let deadline = std::time::Instant::now() + USAGE_SCRIPT_TIMEOUT;
    runtime.set_interrupt_handler(Some(Box::new(move || std::time::Instant::now() > deadline)));
    Ok(runtime)
}

#[cfg(test)]
fn evaluate_usage_request(script: &str) -> Result<UsageScriptRequest> {
    let runtime = script_runtime()?;
    let context = Context::full(&runtime).map_err(|source| {
        CompanionError::InvalidConfig(format!("创建余额查询脚本上下文失败: {source}"))
    })?;
    let json = context.with(|ctx| {
        let config: rquickjs::Object = ctx.eval(script).map_err(|source| {
            CompanionError::InvalidConfig(format!("解析余额查询脚本失败: {source}"))
        })?;
        let request: rquickjs::Object = config.get("request").map_err(|source| {
            CompanionError::InvalidConfig(format!("余额查询脚本缺少 request: {source}"))
        })?;
        ctx.json_stringify(request)
            .map_err(|source| {
                CompanionError::InvalidConfig(format!("序列化余额查询 request 失败: {source}"))
            })?
            .ok_or_else(|| CompanionError::InvalidConfig("余额查询 request 为空".to_string()))?
            .get::<String>()
            .map_err(|source| {
                CompanionError::InvalidConfig(format!("读取余额查询 request 失败: {source}"))
            })
    })?;
    serde_json::from_str(&json).map_err(|source| {
        CompanionError::InvalidConfig(format!("余额查询 request 格式无效: {source}"))
    })
}

fn replace_usage_request_variables(
    mut request: UsageScriptRequest,
    query: &codex_companion_core::ProviderUsageQuery,
    credentials: &UsageQueryCredentials,
) -> UsageScriptRequest {
    let effective_base_url = usage_query_effective_base_url(query);
    let replacements = [
        ("{{baseUrl}}", effective_base_url.as_str()),
        ("{{apiKey}}", credentials.api_key.as_deref().unwrap_or("")),
        (
            "{{accessToken}}",
            credentials.access_token.as_deref().unwrap_or(""),
        ),
        ("{{userId}}", credentials.user_id.as_deref().unwrap_or("")),
    ];
    let replace = |value: String| {
        let mut result = String::new();
        let mut rest = value.as_str();
        while let Some((offset, placeholder, replacement)) = replacements
            .iter()
            .filter_map(|(placeholder, replacement)| {
                rest.find(placeholder)
                    .map(|offset| (offset, *placeholder, *replacement))
            })
            .min_by_key(|(offset, _, _)| *offset)
        {
            result.push_str(&rest[..offset]);
            result.push_str(replacement);
            rest = &rest[offset + placeholder.len()..];
        }
        result.push_str(rest);
        result
    };
    request.url = replace(request.url);
    request.method = replace(request.method);
    request.headers = request
        .headers
        .into_iter()
        .map(|(name, value)| (replace(name), replace(value)))
        .collect();
    request.body = request.body.map(replace);
    request
}

fn usage_query_effective_base_url(query: &codex_companion_core::ProviderUsageQuery) -> String {
    match query.template {
        ProviderUsageQueryTemplate::NewApi
        | ProviderUsageQueryTemplate::OpenRouter
        | ProviderUsageQueryTemplate::Api88 => Url::parse(query.base_url.trim())
            .ok()
            .and_then(|url| {
                let origin = url.origin().ascii_serialization();
                (origin != "null").then_some(origin)
            })
            .unwrap_or_else(|| query.base_url.trim().trim_end_matches('/').to_string()),
        ProviderUsageQueryTemplate::General | ProviderUsageQueryTemplate::Custom => {
            query.base_url.trim().trim_end_matches('/').to_string()
        }
    }
}

fn usage_request_targets_relay(
    request_url: &str,
    relay: &codex_companion_core::RelayConfig,
) -> bool {
    let Ok(url) = Url::parse(request_url) else {
        return false;
    };
    if url.port_or_known_default() != Some(relay.port) {
        return false;
    }
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host.trim_matches(['[', ']']) == relay.host.trim_matches(['[', ']'])
    }) || matches!(url.host(),Some(Host::Ipv4(ip)) if ip.is_loopback() || ip.is_unspecified())
        || matches!(url.host(),Some(Host::Ipv6(ip)) if ip.is_loopback() || ip.is_unspecified())
}

fn validate_usage_request_url(
    request_url: &str,
    base_url: &str,
    template: ProviderUsageQueryTemplate,
) -> Result<()> {
    let request = Url::parse(request_url)
        .map_err(|source| CompanionError::InvalidConfig(format!("余额查询 URL 无效: {source}")))?;
    let base = Url::parse(base_url).map_err(|source| {
        CompanionError::InvalidConfig(format!("余额查询 Base URL 无效: {source}"))
    })?;
    let request_loopback = matches!(request.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(request.host(), Some(Host::Ipv6(ip)) if ip.is_loopback())
        || matches!(request.host(), Some(Host::Domain(host)) if host.eq_ignore_ascii_case("localhost"));
    if request.scheme() != "https" && !(request.scheme() == "http" && request_loopback) {
        return Err(CompanionError::InvalidConfig(
            "余额查询只允许 HTTPS，localhost 可使用 HTTP".to_string(),
        ));
    }
    let cross_origin = request.scheme() != base.scheme()
        || request.host_str() != base.host_str()
        || request.port_or_known_default() != base.port_or_known_default();
    if template != ProviderUsageQueryTemplate::Custom && cross_origin {
        return Err(CompanionError::InvalidConfig(
            "余额查询请求必须与查询 Base URL 同源".to_string(),
        ));
    }
    Ok(())
}

pub async fn test_configured_usage_query(
    store: &codex_companion_core::ConfigStore,
    input: ProviderUsageQueryTestInput,
) -> Result<ProviderAccountInfo> {
    let config = store.load()?;
    let provider = match input.provider_id.as_deref() {
        Some(provider_id) => {
            crate::validate::validate_id(provider_id)?;
            Some(config.providers.get(provider_id).cloned().ok_or_else(|| {
                CompanionError::InvalidConfig(format!("unknown provider: {provider_id}"))
            })?)
        }
        None => None,
    };
    let mut credentials = provider
        .as_ref()
        .and_then(|provider| load_usage_query_credentials(&store.data_dir(), &provider.id).ok())
        .unwrap_or_default();
    if let Some(api_key) = input
        .usage_query
        .api_key
        .as_deref()
        .and_then(normalize_optional)
        .or_else(|| {
            input
                .provider_api_key
                .as_deref()
                .and_then(normalize_optional)
        })
        .or_else(|| provider.as_ref().and_then(resolve_auth_token))
    {
        credentials.api_key = Some(api_key);
    }
    if let Some(access_token) = input
        .usage_query
        .access_token
        .as_deref()
        .and_then(normalize_optional)
    {
        credentials.access_token = Some(access_token);
    }
    if let Some(user_id) = input
        .usage_query
        .user_id
        .as_deref()
        .and_then(normalize_optional)
    {
        credentials.user_id = Some(user_id);
    }
    if matches!(
        input.usage_query.template,
        ProviderUsageQueryTemplate::NewApi
    ) && (credentials.access_token.is_none() || credentials.user_id.is_none())
    {
        return Err(CompanionError::InvalidConfig(
            "NewAPI 余量查询缺少访问令牌或用户 ID".to_string(),
        ));
    }
    let base_url = input
        .usage_query
        .base_url
        .as_deref()
        .and_then(normalize_optional)
        .unwrap_or_else(|| input.provider_base_url.trim().to_string());
    let query = codex_companion_core::ProviderUsageQuery {
        template: input.usage_query.template,
        base_url,
        script: input
            .usage_query
            .script
            .as_deref()
            .and_then(normalize_optional)
            .unwrap_or_else(|| usage_query_preset(input.usage_query.template)),
        timeout_seconds: input.usage_query.timeout_seconds.clamp(2, 30),
    };
    let builder = match provider.as_ref() {
        Some(provider) => codex_companion_core::runtime_preferences::provider_http_client_builder(
            store,
            &provider.id,
        )?,
        None => codex_companion_core::runtime_preferences::provider_http_client_builder(store, "")?,
    };
    let client = builder
        .timeout(std::time::Duration::from_secs(query.timeout_seconds))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|source| {
            CompanionError::InvalidConfig(format!("创建余额查询客户端失败: {source}"))
        })?;
    let relay = store.load()?.relay;
    let result =
        fetch_configured_usage_with_relay(&client, &query, &credentials, Some(&relay)).await?;
    let mut account = ProviderAccountInfo::default();
    apply_configured_usage_to_account(&mut account, &result)?;
    account.last_refresh_at = Some(Utc::now().to_rfc3339());
    Ok(account)
}

fn apply_configured_usage_to_account(
    account: &mut ProviderAccountInfo,
    value: &serde_json::Value,
) -> Result<()> {
    let valid = value
        .get("isValid")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    if !valid {
        let message = value
            .get("invalidMessage")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("查询失败");
        return Err(CompanionError::InvalidConfig(format!(
            "余额查询失败: {message}"
        )));
    }
    let remaining = value.get("remaining").and_then(serde_json::Value::as_f64);
    let used = value.get("used").and_then(serde_json::Value::as_f64);
    let total = value
        .get("total")
        .and_then(serde_json::Value::as_f64)
        .or_else(|| {
            remaining
                .zip(used)
                .map(|(remaining, used)| remaining + used)
        });
    if remaining.is_none() && used.is_none() && total.is_none() {
        return Err(CompanionError::InvalidConfig(
            "余额查询结果缺少 remaining、used 或 total".to_string(),
        ));
    }
    let unit = value
        .get("unit")
        .and_then(serde_json::Value::as_str)
        .filter(|unit| !unit.trim().is_empty())
        .unwrap_or("USD");
    account.subscription_type = value
        .get("planName")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| account.subscription_type.clone());
    account.subscription_status = Some(if remaining.unwrap_or(1.0) > 0.0 {
        "可用".to_string()
    } else {
        "额度耗尽".to_string()
    });
    account.quota_label = Some(
        value
            .get("quotaLabel")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{unit} 余额")),
    );
    account.quota_percent = None;
    account.quota_reset_at = None;
    account.quota_windows.clear();
    account.usage_available = remaining;
    account.usage_used = used;
    account.usage_total = total;
    if let Some(key) = value.get("api88Key").filter(|key| key.is_object()) {
        let remaining = key.get("remaining").and_then(serde_json::Value::as_f64);
        let total = key.get("total").and_then(serde_json::Value::as_f64);
        if let Some(percent) = remaining
            .zip(total)
            .filter(|(_, total)| *total > 0.0)
            .map(|(remaining, total)| (remaining / total * 100.0).clamp(0.0, 100.0))
        {
            account.quota_percent = Some(percent);
            account.quota_windows.push(ProviderQuotaWindow {
                label: "88API Key 限额".into(),
                remaining_percent: percent,
                reset_at: None,
                window_minutes: None,
            });
        }
        if remaining.is_some_and(|value| value <= 0.0) {
            account.subscription_status = Some("Key 额度耗尽".into());
        }
    }
    Ok(())
}

pub fn provider_supports_api_key_usage(provider: &ProviderConfig) -> bool {
    if provider
        .account
        .as_ref()
        .and_then(|account| account.usage_query.as_ref())
        .is_some()
    {
        return true;
    }
    if provider.kind == ProviderKind::RelayProvider {
        return true;
    }
    if provider.kind != ProviderKind::OpenAiCompatible {
        return false;
    }
    let Ok(url) = Url::parse(provider.base_url.trim()) else {
        return false;
    };
    let host = url
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    !host.is_empty() && host != "api.openai.com"
}

async fn fetch_api_usage(
    client: &reqwest::Client,
    usage_url: &str,
    token: &str,
) -> std::result::Result<serde_json::Value, String> {
    let mut last_error = None;
    for attempt in 0..3 {
        match fetch_api_usage_once(client, usage_url, token).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let retryable = error.retryable;
                last_error = Some(error.message);
                if !retryable || attempt == 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(150 * (attempt + 1))).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "余量接口不可用".to_string()))
}

struct UsageFetchError {
    message: String,
    retryable: bool,
}

async fn fetch_api_usage_once(
    client: &reqwest::Client,
    usage_url: &str,
    token: &str,
) -> std::result::Result<serde_json::Value, UsageFetchError> {
    let response = client
        .get(usage_url)
        .bearer_auth(token)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|source| UsageFetchError {
            message: format!("请求失败: {source}"),
            retryable: true,
        })?;
    let status = response.status();
    let body = read_response_bytes_limited(response, USAGE_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|source| UsageFetchError {
            message: format!("读取响应失败: {source}"),
            retryable: true,
        })?;
    if !status.is_success() {
        return Err(UsageFetchError {
            message: format!("{status} [body_len:{}]", body.len()),
            retryable: status.is_server_error(),
        });
    }
    let value =
        serde_json::from_slice::<serde_json::Value>(&body).map_err(|source| UsageFetchError {
            message: format!("解析 JSON 失败: {source}"),
            retryable: false,
        })?;
    if value
        .get("success")
        .and_then(serde_json::Value::as_bool)
        .is_some_and(|success| !success)
        || value
            .get("code")
            .and_then(serde_json::Value::as_bool)
            .is_some_and(|success| !success)
    {
        let message = value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(response_error_detail)
            .unwrap_or_else(|| "余量接口返回失败".to_string());
        return Err(UsageFetchError {
            message,
            retryable: false,
        });
    }
    Ok(value)
}

async fn fetch_account_profile(
    client: &reqwest::Client,
    access_token: &str,
    account_id: Option<&str>,
) -> std::result::Result<AccountProfile, OfficialAccountRefreshError> {
    let mut last_error = None;
    for (url, target_path, include_timezone) in [
        (
            ACCOUNT_CHECK_URL,
            "/backend-api/accounts/check/v4-2023-04-27",
            true,
        ),
        (
            LEGACY_ACCOUNT_CHECK_URL,
            "/backend-api/wham/accounts/check",
            false,
        ),
    ] {
        match fetch_account_profile_once(
            client,
            access_token,
            account_id,
            url,
            target_path,
            include_timezone,
        )
        .await
        {
            Ok(profile) => return Ok(profile),
            Err(error) => {
                if !matches!(error.status, Some(404 | 405)) {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| "账号信息接口不可用".to_string().into()))
}

async fn fetch_account_profile_once(
    client: &reqwest::Client,
    access_token: &str,
    account_id: Option<&str>,
    url: &str,
    target_path: &str,
    include_timezone: bool,
) -> std::result::Result<AccountProfile, OfficialAccountRefreshError> {
    let mut request =
        client
            .get(url)
            .headers(chatgpt_web_headers(access_token, account_id, target_path)?);
    if include_timezone {
        let timezone_offset_min = -(Local::now().offset().local_minus_utc() / 60);
        request = request.query(&[("timezone_offset_min", timezone_offset_min)]);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("请求账号信息失败: {error}"))?;
    let status = response.status();
    let retry_after_seconds = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| codex_companion_health::retry_after_seconds(v, Utc::now()));
    let body = read_response_bytes_limited(response, USAGE_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|error| format!("读取账号信息响应失败: {error}"))?;
    if !status.is_success() {
        return Err(OfficialAccountRefreshError {
            status: Some(status.as_u16()),
            retry_after_seconds,
            message: format!(
                "账号信息接口返回 {status} [error_code:{}] [body_len:{}]",
                extract_error_code(&body).unwrap_or_default(),
                body.len()
            ),
        });
    }
    let value = serde_json::from_slice::<serde_json::Value>(&body)
        .map_err(|error| format!("账号信息 JSON 解析失败: {error}"))?;
    Ok(parse_account_profile(&value, account_id))
}

async fn fetch_usage_once(
    client: &reqwest::Client,
    headers: HeaderMap,
    url: &str,
) -> std::result::Result<UsageResponse, OfficialAccountRefreshError> {
    let error = |message| OfficialAccountRefreshError {
        status: None,
        message,
        retry_after_seconds: None,
    };
    // One attempt per scheduled refresh. Backoff belongs to the scheduler, not
    // a tight retry loop inside the endpoint client.
    let response = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|source| error(format!("请求 Codex 额度失败: {source}")))?;
    let status = response.status();
    let retry_after_seconds = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| codex_companion_health::retry_after_seconds(value, Utc::now()));
    let body = read_response_bytes_limited(response, USAGE_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|source| error(format!("读取 Codex 额度响应失败: {source}")))?;
    if !status.is_success() {
        let code = extract_error_code(&body)
            .map(|code| format!(" [error_code:{code}]"))
            .unwrap_or_default();
        return Err(OfficialAccountRefreshError {
            status: Some(status.as_u16()),
            message: format!(
                "Codex 额度接口返回 {status}{code} [body_len:{}]",
                body.len()
            ),
            retry_after_seconds,
        });
    }
    serde_json::from_slice::<UsageResponse>(&body)
        .map_err(|source| error(format!("解析 Codex 额度 JSON 失败: {source}")))
}

fn codex_headers(
    access_token: &str,
    account_id: Option<&str>,
) -> std::result::Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {access_token}"))
            .map_err(|error| format!("构建 Authorization 头失败: {error}"))?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&codex_user_agent())
            .map_err(|error| format!("构建 User-Agent 头失败: {error}"))?,
    );
    headers.insert("originator", HeaderValue::from_static(CODEX_ORIGINATOR));
    if let Some(account_id) = account_id.and_then(normalize_optional) {
        headers.insert(
            "ChatGPT-Account-Id",
            HeaderValue::from_str(&account_id)
                .map_err(|error| format!("构建 ChatGPT-Account-Id 头失败: {error}"))?,
        );
    }
    Ok(headers)
}

fn chatgpt_web_headers(
    access_token: &str,
    account_id: Option<&str>,
    target_path: &str,
) -> std::result::Result<HeaderMap, String> {
    let mut headers = codex_headers(access_token, account_id)?;
    // This separate subscription endpoint retains its existing web contract,
    // as does Cockpit. Do not project that identity onto the quota endpoint.
    headers.remove("originator");
    headers.insert(REFERER, HeaderValue::from_static(CHATGPT_WEB_REFERER));
    headers.insert(USER_AGENT, HeaderValue::from_static(CHATGPT_WEB_USER_AGENT));
    headers.insert(
        "x-openai-target-path",
        HeaderValue::from_str(target_path)
            .map_err(|error| format!("构建 x-openai-target-path 头失败: {error}"))?,
    );
    headers.insert(
        "x-openai-target-route",
        HeaderValue::from_str(target_path)
            .map_err(|error| format!("构建 x-openai-target-route 头失败: {error}"))?,
    );
    Ok(headers)
}

fn codex_user_agent() -> String {
    crate::codex_identity::quota_user_agent(None)
}

fn parse_account_profile(value: &serde_json::Value, expected_id: Option<&str>) -> AccountProfile {
    let records = collect_account_records(value);
    if records.is_empty() {
        return AccountProfile::default();
    }
    let selected = expected_id
        .and_then(|expected| {
            records.iter().copied().find(|record| {
                pick_first_string(
                    &[*record],
                    &[
                        &["id"],
                        &["account_id"],
                        &["accountId"],
                        &["chatgpt_account_id"],
                        &["workspace_id"],
                        &["account", "id"],
                        &["account", "account_id"],
                        &["account", "accountId"],
                        &["account", "chatgpt_account_id"],
                        &["account", "workspace_id"],
                    ],
                )
                .as_deref()
                    == Some(expected)
            })
        })
        .or_else(|| {
            value
                .get("account_ordering")
                .and_then(serde_json::Value::as_array)
                .and_then(|items| items.first())
                .and_then(serde_json::Value::as_str)
                .and_then(|key| value.get("accounts").and_then(|accounts| accounts.get(key)))
                .filter(|record| record.is_object())
        })
        .or_else(|| records.first().copied())
        .unwrap_or(value);

    AccountProfile {
        name: pick_first_string(
            &[selected],
            &[
                &["name"],
                &["display_name"],
                &["displayName"],
                &["account_name"],
                &["organization_name"],
                &["workspace_name"],
                &["title"],
                &["account", "name"],
                &["account", "display_name"],
                &["account", "displayName"],
                &["account", "account_name"],
                &["account", "organization_name"],
                &["account", "workspace_name"],
                &["account", "title"],
            ],
        ),
        structure: pick_first_string(
            &[selected],
            &[
                &["structure"],
                &["account_structure"],
                &["accountStructure"],
                &["kind"],
                &["type"],
                &["account_type"],
                &["account", "structure"],
                &["account", "account_structure"],
                &["account", "accountStructure"],
                &["account", "kind"],
                &["account", "type"],
                &["account", "account_type"],
            ],
        ),
        account_id: pick_first_string(
            &[selected],
            &[
                &["id"],
                &["account_id"],
                &["accountId"],
                &["chatgpt_account_id"],
                &["workspace_id"],
                &["account", "id"],
                &["account", "account_id"],
                &["account", "accountId"],
                &["account", "chatgpt_account_id"],
                &["account", "workspace_id"],
            ],
        ),
        plan_type: pick_first_string(
            &[selected],
            &[
                &["plan_type"],
                &["planType"],
                &["auth_file_plan_type"],
                &["chatgpt_plan_type"],
                &["subscription", "plan_type"],
                &["entitlement", "plan_type"],
                &["entitlement", "subscription_plan"],
                &["account", "plan_type"],
                &["account", "planType"],
            ],
        ),
        subscription_active_until: pick_first_string(
            &[selected],
            &[
                &["subscription_active_until"],
                &["subscriptionActiveUntil"],
                &["chatgpt_subscription_active_until"],
                &["subscription", "active_until"],
                &["subscription", "activeUntil"],
                &["entitlement", "subscription_active_until"],
                &["entitlement", "expires_at"],
                &["account", "subscription_active_until"],
                &["account", "subscriptionActiveUntil"],
                &["account", "expires_at"],
            ],
        ),
    }
}

fn collect_account_records(value: &serde_json::Value) -> Vec<&serde_json::Value> {
    let mut records = Vec::new();
    for path in [
        &["accounts"][..],
        &["data", "accounts"][..],
        &["account_items"][..],
        &["items"][..],
    ] {
        if let Some(array) = get_path(value, path).and_then(serde_json::Value::as_array) {
            records.extend(array.iter().filter(|item| item.is_object()));
        }
    }
    if records.is_empty() {
        if let Some(object) = value.get("accounts").and_then(serde_json::Value::as_object) {
            records.extend(object.values().filter(|item| item.is_object()));
        }
    }
    if records.is_empty() && value.is_object() {
        records.push(value);
    }
    records
}

fn apply_usage_to_account(account: &mut ProviderAccountInfo, usage: UsageResponse) {
    for additional in &usage.additional_rate_limits {
        let Some(rate) = &additional.rate_limit else {
            continue;
        };
        let Some(pool) = additional
            .limit_name
            .as_deref()
            .or(additional.metered_feature.as_deref())
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let windows = [
            window_summary("5h", rate.primary_window.as_ref()),
            window_summary("Week", rate.secondary_window.as_ref()),
        ]
        .into_iter()
        .flatten()
        .collect();
        codex_companion_core::quota_observation::merge_observation(
            account,
            &codex_companion_core::quota_observation::QuotaObservation {
                pool: pool.to_lowercase(),
                windows,
            },
            Utc::now(),
        );
    }
    if let Some(plan_type) = usage.plan_type.as_ref() {
        account.subscription_type = Some(plan_type.to_ascii_uppercase());
    }
    let limit_reached = usage
        .rate_limit
        .as_ref()
        .and_then(|rate| rate.limit_reached)
        .unwrap_or(false);
    let allowed = usage
        .rate_limit
        .as_ref()
        .and_then(|rate| rate.allowed)
        .unwrap_or(!limit_reached);
    account.subscription_status = Some(if limit_reached || !allowed {
        "额度耗尽".to_string()
    } else {
        "可用".to_string()
    });

    let windows = usage_windows(&usage);
    account.quota_hourly_present = usage
        .rate_limit
        .as_ref()
        .map(|rate| rate.primary_window.is_some());
    account.quota_weekly_present = usage
        .rate_limit
        .as_ref()
        .map(|rate| rate.secondary_window.is_some());
    account.quota_windows.clear();
    account.quota_percent = None;
    account.quota_reset_at = None;
    account.quota_label = None;
    if !windows.is_empty() {
        let primary_windows = primary_usage_windows(&usage);
        let summary_windows = if primary_windows.is_empty() {
            &windows
        } else {
            &primary_windows
        };
        let lowest = summary_windows
            .iter()
            .min_by(|left, right| {
                left.remaining_percent
                    .partial_cmp(&right.remaining_percent)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .cloned();
        account.quota_label = Some(
            summary_windows
                .iter()
                .map(|window| format!("{} {}%", window.label, window.remaining_percent.round()))
                .collect::<Vec<_>>()
                .join(" / "),
        );
        if let Some(window) = lowest {
            account.quota_percent = Some(window.remaining_percent);
            account.quota_reset_at = window.reset_at;
        }
        account.quota_windows = windows;
    }
}

fn apply_api_key_usage_to_account(account: &mut ProviderAccountInfo, value: &serde_json::Value) {
    if apply_public_key_usage_to_account(account, value) {
        return;
    }

    let usage = usage_record(value);
    let total = pick_first_number(
        usage,
        &[
            &["total_granted"],
            &["total"],
            &["total_quota"],
            &["quota"],
            &["quota_total"],
            &["total_usd_granted"],
            &["limit"],
            &["quota_limit"],
            &["quotaLimit"],
        ],
    );
    let used = pick_first_number(
        usage,
        &[
            &["total_used"],
            &["used"],
            &["used_quota"],
            &["quota_used"],
            &["total_usd_used"],
            &["usage"],
        ],
    );
    let available = pick_first_number(
        usage,
        &[
            &["total_available"],
            &["available"],
            &["remaining"],
            &["remaining_quota"],
            &["quota_remaining"],
            &["quotaRemaining"],
            &["total_usd_available"],
            &["limit_remaining"],
            &["limitRemaining"],
        ],
    );
    let unlimited = pick_first_bool(
        usage,
        &[
            &["unlimited_quota"],
            &["unlimited"],
            &["is_unlimited"],
            &["unlimitedQuota"],
        ],
    )
    .unwrap_or(false);
    let summary = pick_first_string(
        &[usage],
        &[
            &["summary_display"],
            &["summaryDisplay"],
            &["display"],
            &["description"],
        ],
    );
    let expires_at = pick_first_timestamp(
        usage,
        &[
            &["expires_at"],
            &["expiresAt"],
            &["expire_at"],
            &["expireAt"],
            &["access_until"],
            &["accessUntil"],
        ],
    );

    account.usage_total = if unlimited { None } else { total };
    account.usage_used = used;
    account.usage_available = if unlimited { None } else { available };
    account.valid_until = expires_at.clone().or_else(|| account.valid_until.clone());
    account.quota_reset_at = if unlimited {
        expires_at.clone()
    } else {
        expires_at
            .clone()
            .or_else(|| account.quota_reset_at.clone())
    };

    let remaining_percent = if unlimited {
        Some(100.0)
    } else {
        available.zip(total).and_then(|(available, total)| {
            if total > 0.0 {
                Some((available / total * 100.0).clamp(0.0, 100.0))
            } else {
                None
            }
        })
    };
    if let Some(percent) = remaining_percent {
        account.quota_percent = Some(percent);
        account.quota_windows = if unlimited {
            Vec::new()
        } else {
            vec![ProviderQuotaWindow {
                label: "API".to_string(),
                remaining_percent: percent,
                reset_at: expires_at,
                window_minutes: None,
            }]
        };
    }
    account.quota_label = if unlimited {
        Some("不限量".to_string())
    } else {
        summary.or_else(|| match (available, total) {
            (Some(available), Some(total)) if total > 0.0 => Some(format!(
                "{} / {}",
                compact_number(available),
                compact_number(total)
            )),
            (Some(available), _) => Some(format!("剩余 {}", compact_number(available))),
            _ => account.quota_label.clone(),
        })
    };
    account.subscription_status = Some(if unlimited || remaining_percent.unwrap_or(0.0) > 0.0 {
        "可用".to_string()
    } else {
        "额度耗尽".to_string()
    });
}

fn apply_public_key_usage_to_account(
    account: &mut ProviderAccountInfo,
    value: &serde_json::Value,
) -> bool {
    let has_public_usage_shape = value.get("mode").is_some()
        || value.get("balance").is_some()
        || value.get("remaining").is_some()
        || value.get("quota").is_some()
        || value.get("quotaLimit").is_some()
        || value.get("quotaRemaining").is_some()
        || value.get("accessUntil").is_some()
        || value.get("rate_limits").is_some()
        || value.get("daily_usage").is_some()
        || value
            .get("usage")
            .and_then(|usage| usage.get("today"))
            .is_some();
    if !has_public_usage_shape {
        return false;
    }

    let mode = pick_first_string(&[value], &[&["mode"]]);
    let plan_name = pick_first_string(
        &[value],
        &[
            &["planName"],
            &["plan_name"],
            &["subscription", "planName"],
            &["subscription", "plan_name"],
            &["subscription", "name"],
        ],
    );
    let status = pick_first_string(&[value], &[&["status"]]);
    let balance = pick_first_number(
        value,
        &[&["balance"], &["wallet_balance"], &["walletBalance"]],
    );
    let remaining = pick_first_number(
        value,
        &[
            &["remaining"],
            &["quota", "remaining"],
            &["quota_remaining"],
            &["quotaRemaining"],
        ],
    );
    let quota_total = pick_first_number(
        value,
        &[
            &["quota", "limit"],
            &["quota", "total"],
            &["quota", "total_granted"],
            &["limit"],
            &["quota_limit"],
            &["quotaLimit"],
        ],
    );
    let quota_used = pick_first_number(
        value,
        &[&["quota", "used"], &["quota", "total_used"], &["used"]],
    );
    let quota_remaining = pick_first_number(
        value,
        &[
            &["quota", "remaining"],
            &["remaining"],
            &["quota_remaining"],
            &["quotaRemaining"],
        ],
    );
    let expires_at = pick_first_timestamp(
        value,
        &[
            &["expires_at"],
            &["expiresAt"],
            &["subscription", "expires_at"],
            &["subscription", "expiresAt"],
            &["access_until"],
            &["accessUntil"],
        ],
    );

    let usage_available = quota_remaining.or(remaining).or(balance);
    account.usage_available = usage_available;
    account.usage_total = quota_total;
    account.usage_used = quota_used;
    account.valid_until = expires_at.clone().or_else(|| account.valid_until.clone());
    account.quota_reset_at = expires_at
        .clone()
        .or_else(|| account.quota_reset_at.clone());

    if let Some(plan_name) = plan_name {
        account.subscription_type = Some(plan_name);
    } else if mode.as_deref() == Some("quota_limited") {
        account.subscription_type = Some("Quota".to_string());
    } else {
        account.subscription_type = account
            .subscription_type
            .clone()
            .or_else(|| Some("API Key".to_string()));
    }

    let remaining_percent = quota_remaining
        .zip(quota_total)
        .and_then(|(remaining, total)| {
            if total > 0.0 {
                Some((remaining / total * 100.0).clamp(0.0, 100.0))
            } else {
                None
            }
        });
    if let Some(percent) = remaining_percent {
        account.quota_percent = Some(percent);
        account.quota_windows = vec![ProviderQuotaWindow {
            label: "API".to_string(),
            remaining_percent: percent,
            reset_at: expires_at.clone(),
            window_minutes: None,
        }];
    } else {
        let windows = public_usage_windows(value);
        if !windows.is_empty() {
            if let Some(lowest) = windows.iter().min_by(|left, right| {
                left.remaining_percent
                    .partial_cmp(&right.remaining_percent)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) {
                account.quota_percent = Some(lowest.remaining_percent);
                account.quota_reset_at = lowest.reset_at.clone();
            }
            account.quota_windows = windows;
        } else {
            account.quota_percent = None;
            account.quota_windows.clear();
        }
    }

    account.quota_label = if balance.is_some() && remaining_percent.is_none() {
        Some("账户余额".to_string())
    } else if quota_total.is_some() || remaining.is_some() || quota_remaining.is_some() {
        Some("剩余额度".to_string())
    } else {
        account.quota_label.clone()
    };
    account.subscription_status = Some(
        if status.as_deref() == Some("quota_exhausted")
            || usage_available.is_some_and(|available| available <= 0.0)
        {
            "额度耗尽".to_string()
        } else {
            "可用".to_string()
        },
    );
    true
}

fn public_usage_windows(value: &serde_json::Value) -> Vec<ProviderQuotaWindow> {
    let mut windows = Vec::new();
    if let Some(rate_limits) = value
        .get("rate_limits")
        .and_then(serde_json::Value::as_array)
    {
        for item in rate_limits {
            let label =
                pick_first_string(&[item], &[&["window"]]).unwrap_or_else(|| "Window".to_string());
            let Some(limit) = pick_first_number(item, &[&["limit"]]) else {
                continue;
            };
            if limit <= 0.0 {
                continue;
            }
            let used = pick_first_number(item, &[&["used"]]).unwrap_or(0.0);
            windows.push(ProviderQuotaWindow {
                label: public_window_label(&label),
                remaining_percent: ((limit - used).max(0.0) / limit * 100.0).clamp(0.0, 100.0),
                reset_at: pick_first_timestamp(item, &[&["reset_at"], &["resetAt"]]),
                window_minutes: public_window_minutes(&label),
            });
        }
    }

    if let Some(subscription) = value
        .get("subscription")
        .filter(|subscription| subscription.is_object())
    {
        for (label, usage_key, limit_key, reset_key) in [
            (
                "Day",
                "daily_usage_usd",
                "daily_limit_usd",
                "daily_window_resets_at",
            ),
            (
                "Week",
                "weekly_usage_usd",
                "weekly_limit_usd",
                "weekly_window_resets_at",
            ),
            (
                "Month",
                "monthly_usage_usd",
                "monthly_limit_usd",
                "monthly_window_resets_at",
            ),
        ] {
            let Some(limit) = pick_first_number(subscription, &[&[limit_key]]) else {
                continue;
            };
            if limit <= 0.0 {
                continue;
            }
            let used = pick_first_number(subscription, &[&[usage_key]]).unwrap_or(0.0);
            windows.push(ProviderQuotaWindow {
                label: label.to_string(),
                remaining_percent: ((limit - used).max(0.0) / limit * 100.0).clamp(0.0, 100.0),
                reset_at: pick_first_timestamp(subscription, &[&[reset_key]]),
                window_minutes: match label {
                    "Day" => Some(1_440),
                    "Week" => Some(10_080),
                    "Month" => Some(43_200),
                    _ => None,
                },
            });
        }
    }
    windows
}

fn public_window_label(value: &str) -> String {
    match value {
        "5h" => "5h".to_string(),
        "1d" => "Day".to_string(),
        "7d" => "Week".to_string(),
        other => other.to_string(),
    }
}

fn public_window_minutes(value: &str) -> Option<i64> {
    match value {
        "5h" => Some(300),
        "1d" => Some(1_440),
        "7d" => Some(10_080),
        _ => None,
    }
}

fn usage_windows(usage: &UsageResponse) -> Vec<ProviderQuotaWindow> {
    let mut windows = primary_usage_windows(usage);
    for additional in &usage.additional_rate_limits {
        let Some(rate_limit) = additional.rate_limit.as_ref() else {
            continue;
        };
        let name = additional
            .limit_name
            .as_deref()
            .or(additional.metered_feature.as_deref())
            .map(additional_limit_label)
            .unwrap_or_else(|| "Model".to_string());
        for window in [
            window_summary("5h", rate_limit.primary_window.as_ref()),
            window_summary("Week", rate_limit.secondary_window.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            windows.push(ProviderQuotaWindow {
                label: format!("{name} {}", window.label),
                ..window
            });
        }
    }
    windows
}

fn primary_usage_windows(usage: &UsageResponse) -> Vec<ProviderQuotaWindow> {
    let Some(rate_limit) = usage.rate_limit.as_ref() else {
        return Vec::new();
    };
    [
        window_summary("5h", rate_limit.primary_window.as_ref()),
        window_summary("Week", rate_limit.secondary_window.as_ref()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn additional_limit_label(value: &str) -> String {
    value
        .replace(['_', '-'], " ")
        .split_whitespace()
        .map(|word| match word.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_string(),
            "codex" => "Codex".to_string(),
            "spark" => "Spark".to_string(),
            _ => word.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn window_summary(
    fallback_label: &str,
    window: Option<&WindowInfo>,
) -> Option<ProviderQuotaWindow> {
    let window = window?;
    let used = window
        .used_percent
        .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))?;
    let window_minutes = window.limit_window_seconds.and_then(|seconds| {
        if seconds > 0 {
            Some((seconds + 59) / 60)
        } else {
            None
        }
    });
    Some(ProviderQuotaWindow {
        label: window_label(window_minutes, fallback_label),
        remaining_percent: 100.0 - used,
        reset_at: reset_at_iso(window),
        window_minutes,
    })
}

fn window_label(window_minutes: Option<i64>, fallback: &str) -> String {
    let Some(minutes) = window_minutes else {
        return fallback.to_string();
    };
    if minutes >= 43_200 {
        "30d".to_string()
    } else if minutes >= 10_080 {
        "Week".to_string()
    } else if minutes >= 60 && minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

fn reset_at_iso(window: &WindowInfo) -> Option<String> {
    let timestamp = window.reset_at.or_else(|| {
        window.reset_after_seconds.and_then(|seconds| {
            if seconds >= 0 {
                Some(Utc::now().timestamp() + seconds)
            } else {
                None
            }
        })
    })?;
    DateTime::<Utc>::from_timestamp(timestamp, 0).map(|date| date.to_rfc3339())
}

fn extract_error_code(body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    pick_first_string(
        &[&value],
        &[
            &["detail", "code"],
            &["error", "code"],
            &["code"],
            &["error_code"],
        ],
    )
    .map(|value| response_error_detail(&value))
}

fn response_error_detail(value: &str) -> String {
    redact_sensitive_text(value)
        .chars()
        .take(RESPONSE_ERROR_DETAIL_MAX_CHARS)
        .collect()
}

fn api_usage_endpoints(base_url: &str) -> Vec<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let host = Url::parse(trimmed)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
        .unwrap_or_default();
    let mut endpoints = Vec::new();
    if host.contains("openrouter.ai") {
        endpoints.push("https://openrouter.ai/api/v1/auth/key".to_string());
    }
    endpoints.push(public_key_usage_url(trimmed));
    endpoints.push(api_root_url(trimmed, "/v1/usage?days=30"));
    endpoints.push(api_root_url(trimmed, "/api/usage/token/"));
    endpoints.push(new_api_usage_url(trimmed));
    endpoints.push(api_root_url(trimmed, "/api/v1/user/token"));
    endpoints.push(api_root_url(trimmed, "/api/user/self"));
    dedupe_strings(endpoints)
}

fn public_key_usage_url(base_url: &str) -> String {
    format!("{}/usage?days=30", base_url.trim().trim_end_matches('/'))
}

fn new_api_usage_url(base_url: &str) -> String {
    api_root_url(base_url, "/api/usage/token")
}

fn api_root_url(base_url: &str, path: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/v1")
        .or_else(|| trimmed.strip_suffix("/v1/"))
        .unwrap_or(trimmed);
    if root.ends_with("/api") && path.starts_with("/api/") {
        return format!(
            "{}{}",
            root.trim_end_matches('/'),
            path.strip_prefix("/api").unwrap_or(path)
        );
    }
    format!("{}{}", root.trim_end_matches('/'), path)
}

fn dedupe_strings(values: Vec<String>) -> Vec<String> {
    let mut output = Vec::new();
    for value in values {
        if !output.contains(&value) {
            output.push(value);
        }
    }
    output
}

fn usage_record(value: &serde_json::Value) -> &serde_json::Value {
    value
        .get("usage")
        .filter(|usage| usage.is_object())
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| data.get("usage"))
                .filter(|usage| usage.is_object())
        })
        .or_else(|| value.get("data").filter(|data| data.is_object()))
        .or_else(|| {
            value
                .get("profile")
                .and_then(|profile| profile.get("usage"))
                .filter(|usage| usage.is_object())
        })
        .unwrap_or(value)
}

fn pick_first_number(value: &serde_json::Value, paths: &[&[&str]]) -> Option<f64> {
    for path in paths {
        let Some(item) = get_path(value, path) else {
            continue;
        };
        if let Some(number) = item.as_f64() {
            return Some(number);
        }
        if let Some(number) = item
            .as_str()
            .and_then(|text| text.trim().parse::<f64>().ok())
        {
            return Some(number);
        }
    }
    None
}

fn pick_first_bool(value: &serde_json::Value, paths: &[&[&str]]) -> Option<bool> {
    for path in paths {
        let Some(item) = get_path(value, path) else {
            continue;
        };
        if let Some(value) = item.as_bool() {
            return Some(value);
        }
        if let Some(value) = item.as_str() {
            match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => return Some(true),
                "false" | "0" | "no" => return Some(false),
                _ => {}
            }
        }
    }
    None
}

fn pick_first_timestamp(value: &serde_json::Value, paths: &[&[&str]]) -> Option<String> {
    for path in paths {
        let Some(item) = get_path(value, path) else {
            continue;
        };
        if let Some(text) = item.as_str().and_then(normalize_optional) {
            return Some(text);
        }
        if let Some(number) = item.as_i64() {
            if number <= 0 {
                continue;
            }
            if let Some(date) = DateTime::<Utc>::from_timestamp(number, 0) {
                return Some(date.to_rfc3339());
            }
        }
    }
    None
}

fn compact_number(value: f64) -> String {
    if (value.fract()).abs() < f64::EPSILON {
        format!("{}", value as i64)
    } else {
        format!("{value:.2}")
    }
}

fn normalize_optional(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn pick_first_string(value: &[&serde_json::Value], paths: &[&[&str]]) -> Option<String> {
    for source in value {
        for path in paths {
            if let Some(text) = get_path(source, path)
                .and_then(serde_json::Value::as_str)
                .and_then(normalize_optional)
            {
                return Some(text);
            }
        }
    }
    None
}

fn get_path<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a serde_json::Value> {
    let mut cursor = value;
    for key in path {
        cursor = cursor.get(*key)?;
    }
    Some(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn api88_wallet_and_limited_key_are_never_combined() {
        let value = extract_api88_usage(&serde_json::json!({
            "code": true, "data": {"user_quota":{"total_available":"12500000"},
            "unlimited_quota":false, "total_available":"1000000", "total_used":4000000, "total_granted":"5000000"}
        })).unwrap();
        let mut account = ProviderAccountInfo::default();
        apply_configured_usage_to_account(&mut account, &value).unwrap();
        assert_eq!(account.usage_available, Some(25.0));
        assert_eq!(account.usage_used, None);
        assert_eq!(account.usage_total, None);
        assert_eq!(account.quota_percent, Some(20.0));
        let label = account.quota_label.unwrap();
        assert!(label.contains("钱包 ¥25.0000"));
        assert!(label.contains("Key 剩余 ¥2.0000 / 总额度 ¥10.0000 · 已用 ¥8.0000"));
        assert_eq!(account.quota_windows[0].label, "88API Key 限额");
        assert_eq!(
            serde_json::to_string(&ProviderUsageQueryTemplate::Api88).unwrap(),
            "\"api88\""
        );
    }

    #[test]
    fn api88_key_only_unlimited_and_invalid_numeric_cases_are_explicit() {
        let value = extract_api88_usage(&serde_json::json!({"code":true,"data":{"unlimited_quota":false,"total_available":"0","total_used":"500000","total_granted":"500000"}})).unwrap();
        let mut account = ProviderAccountInfo::default();
        apply_configured_usage_to_account(&mut account, &value).unwrap();
        assert_eq!(account.usage_available, Some(0.0));
        assert_eq!(account.usage_used, Some(1.0));
        assert_eq!(account.usage_total, Some(1.0));
        assert!(account.quota_label.unwrap().starts_with("Key 剩余"));
        assert_eq!(account.subscription_status.as_deref(), Some("Key 额度耗尽"));
        assert!(extract_api88_usage(&serde_json::json!({"code":true,"data":{"unlimited_quota":true,"total_available":9999999}})).unwrap_err().to_string().contains("允许查询用户额度"));
        let wallet_only = extract_api88_usage(&serde_json::json!({"code":true,"data":{"unlimited_quota":true,"user_quota":{"total_available":"0"},"total_available":9999999}})).unwrap();
        assert_eq!(wallet_only["remaining"], 0.0);
        assert_eq!(wallet_only["isValid"], true);
        assert!(wallet_only["api88Key"].is_null());
        for invalid in ["NaN", "inf", "1e999", "", "bad"] {
            assert!(extract_api88_usage(
                &serde_json::json!({"code":true,"data":{"user_quota":{"total_available":invalid}}})
            )
            .is_err());
            assert!(api88_amount(&serde_json::json!({"n":invalid}), "n").is_none());
        }
        assert!(extract_api88_usage(
            &serde_json::json!({"code":false,"data":{"user_quota":{"total_available":500000}}})
        )
        .is_err());
    }

    #[test]
    fn api88_credentials_only_target_an_official_https_origin() {
        for base in [
            "https://88api.ai/v1",
            "https://88api.net/openai/v1",
            "https://api.88api.ai/v1",
            "https://codex.88api.net",
        ] {
            let endpoint = api88_usage_url(base).unwrap();
            assert_eq!(endpoint.origin(), Url::parse(base).unwrap().origin());
            assert_eq!(endpoint.path(), "/api/usage/token/");
            assert!(endpoint.query().is_none());
        }
        for base in [
            "http://88api.ai/v1",
            "https://evil88api.ai",
            "https://88api.ai.evil.test",
            "https://88api.net@evil.test",
            "https://user:secret@88api.ai",
            "https://88api.ai?key=secret",
            "https://88api.ai/#fragment",
            "http://127.0.0.1",
            "file:///88api.ai",
        ] {
            assert!(api88_usage_url(base).is_err(), "{base}");
        }
    }

    #[tokio::test]
    async fn api88_rejects_an_untrusted_target_before_network_or_script_execution() {
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::Api88,
            base_url: "https://untrusted.example".into(),
            script: "while(true){}".into(),
            timeout_seconds: 10,
        };
        let credentials = UsageQueryCredentials {
            api_key: Some("fixture-secret".into()),
            ..Default::default()
        };
        let error = fetch_configured_usage(&reqwest::Client::new(), &query, &credentials)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("88API 查询只允许"));
        assert!(!error.contains("fixture-secret"));
    }

    #[test]
    fn usage_placeholders_are_single_pass_and_relay_ports_are_rejected() {
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::Custom,
            base_url: "https://usage.example/v1".into(),
            script: String::new(),
            timeout_seconds: 10,
        };
        let request = UsageScriptRequest {
            url: "{{baseUrl}}/balance".into(),
            method: "GET".into(),
            headers: std::collections::BTreeMap::from([(
                "authorization".into(),
                "Bearer {{apiKey}}".into(),
            )]),
            body: Some("{{apiKey}} {{accessToken}}".into()),
        };
        let credentials = UsageQueryCredentials {
            api_key: Some("literal-{{accessToken}}".into()),
            access_token: Some("second-secret".into()),
            ..Default::default()
        };
        let result = replace_usage_request_variables(request, &query, &credentials);
        assert_eq!(
            result.headers["authorization"],
            "Bearer literal-{{accessToken}}"
        );
        assert_eq!(
            result.body.as_deref(),
            Some("literal-{{accessToken}} second-secret")
        );
        let relay = codex_companion_core::RelayConfig {
            host: "0.0.0.0".into(),
            port: 19999,
            ..Default::default()
        };
        for url in [
            "http://localhost:19999/v1",
            "http://127.0.0.2:19999/v1",
            "http://[::1]:19999/v1",
            "http://0.0.0.0:19999/v1",
        ] {
            assert!(usage_request_targets_relay(url, &relay));
        }
        assert!(!usage_request_targets_relay(
            "https://usage.example:19999/v1",
            &relay
        ));
        assert!(!usage_request_targets_relay(
            "http://localhost:20000/v1",
            &relay
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn usage_script_keeps_one_context_across_async_network_wait() {
        use axum::{routing::get, Json, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/balance",
                    get(|| async { Json(serde_json::json!({"remaining":7})) }),
                ),
            )
            .await
            .unwrap();
        });
        let query = codex_companion_core::ProviderUsageQuery {
            template:ProviderUsageQueryTemplate::Custom,base_url:format!("http://{address}"),timeout_seconds:10,
            script:r#"(() => { let calls = 0; return { get request() { calls++; return { url: '{{baseUrl}}/balance', method: 'GET' }; }, extractor(response) { return { remaining: response.remaining, calls }; } }; })()"#.into(),
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_configured_usage(&client, &query, &UsageQueryCredentials::default()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, serde_json::json!({"remaining":7,"calls":1}));
        server.abort();
    }

    #[tokio::test]
    async fn quota_rate_limit_is_one_request_and_preserves_server_backoff() {
        use axum::{http::StatusCode, routing::get, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        let app = Router::new().route(
            "/usage",
            get(move || {
                let observed = observed.clone();
                async move {
                    observed.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "7200")],
                        r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let error = fetch_usage_once(
            &reqwest::Client::builder().no_proxy().build().unwrap(),
            codex_headers("test-token", Some("test-account")).unwrap(),
            &url,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, Some(429));
        assert_eq!(error.retry_after_seconds, Some(7200));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn profile_failure_retains_status_and_retry_after() {
        use axum::{http::StatusCode, routing::get, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/profile", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/profile",
                    get(|| async {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "600")],
                            r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                        )
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let error = fetch_account_profile_once(
            &reqwest::Client::builder().no_proxy().build().unwrap(),
            "fixture-token",
            Some("fixture-account"),
            &url,
            "/profile",
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, Some(429));
        assert_eq!(error.retry_after_seconds, Some(600));
        assert!(error.message.contains("rate_limit_exceeded"));
        server.abort();
    }

    #[test]
    fn missing_quota_data_is_unknown_not_unlimited() {
        let mut account = ProviderAccountInfo::default();
        apply_usage_to_account(
            &mut account,
            serde_json::from_value(serde_json::json!({})).unwrap(),
        );
        assert_eq!(account.quota_hourly_present, None);
        assert_eq!(account.quota_weekly_present, None);
        apply_usage_to_account(
            &mut account,
            serde_json::from_value(serde_json::json!({"rate_limit":{}})).unwrap(),
        );
        assert_eq!(account.quota_hourly_present, Some(false));
        assert_eq!(account.quota_weekly_present, Some(false));
        apply_usage_to_account(
            &mut account,
            serde_json::from_value(serde_json::json!({"rate_limit":{"primary_window":{}}}))
                .unwrap(),
        );
        assert_eq!(account.quota_hourly_present, Some(true));
        assert!(account.quota_windows.is_empty());
    }

    #[test]
    fn quota_and_profile_headers_keep_separate_upstream_contracts() {
        let quota = codex_headers("token", Some("account")).unwrap();
        assert_eq!(quota.get("originator").unwrap(), CODEX_ORIGINATOR);
        assert!(quota
            .get(USER_AGENT)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Codex Desktop/"));
        let profile =
            chatgpt_web_headers("token", Some("account"), "/backend-api/accounts/check").unwrap();
        assert!(profile.get("originator").is_none());
        assert_eq!(profile.get(REFERER).unwrap(), CHATGPT_WEB_REFERER);
        assert_eq!(profile.get(USER_AGENT).unwrap(), CHATGPT_WEB_USER_AGENT);
    }

    #[test]
    fn refreshed_auth_workspace_takes_precedence_over_stale_provider_metadata() {
        let mut provider = provider_config(
            "https://chatgpt.com/backend-api/codex",
            ProviderKind::OfficialCodex,
        );
        provider.account = Some(ProviderAccountInfo {
            account_id: Some("stale-workspace".to_string()),
            ..ProviderAccountInfo::default()
        });

        assert_eq!(
            preferred_official_account_id(&provider, Some("workspace-after-refresh")),
            Some("workspace-after-refresh".to_string())
        );
    }

    #[test]
    fn parses_configured_new_api_balance_in_usd() {
        let value = serde_json::json!({
            "planName": "default",
            "remaining": 264.27,
            "used": 856.17,
            "total": 1120.44,
            "unit": "USD"
        });
        let mut account = ProviderAccountInfo::default();

        apply_configured_usage_to_account(&mut account, &value).expect("parse NewAPI balance");

        assert_eq!(account.subscription_type.as_deref(), Some("default"));
        assert_eq!(account.subscription_status.as_deref(), Some("可用"));
        assert_eq!(account.quota_label.as_deref(), Some("USD 余额"));
        assert_eq!(account.quota_percent, None);
        assert_eq!(account.usage_available, Some(264.27));
        assert_eq!(account.usage_used, Some(856.17));
        assert_eq!(account.usage_total, Some(1120.44));
    }

    #[test]
    fn normalizes_new_api_query_base_to_origin() {
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::NewApi,
            base_url: "https://api.example.com/v1/responses".to_string(),
            script: String::new(),
            timeout_seconds: 10,
        };
        assert_eq!(
            usage_query_effective_base_url(&query),
            "https://api.example.com"
        );
    }

    #[test]
    fn interrupts_non_terminating_usage_scripts() {
        let started = std::time::Instant::now();
        let result = evaluate_usage_request("while (true) {}");

        assert!(result.is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(7),
            "usage script interrupt exceeded its deadline"
        );
    }

    #[test]
    fn rejects_cross_origin_usage_requests() {
        let error = validate_usage_request_url(
            "https://other.example.com/api/user/self",
            "https://api.example.com",
            ProviderUsageQueryTemplate::NewApi,
        )
        .expect_err("cross-origin request must fail");

        assert!(error.to_string().contains("必须与查询 Base URL 同源"));
    }

    #[test]
    fn custom_usage_query_allows_an_explicit_https_origin() {
        validate_usage_request_url(
            "https://balance.example.net/account",
            "https://api.example.com",
            ProviderUsageQueryTemplate::Custom,
        )
        .expect("custom HTTPS request may use another origin");
    }

    #[test]
    fn custom_usage_query_still_rejects_insecure_remote_http() {
        let error = validate_usage_request_url(
            "http://balance.example.net/account",
            "https://api.example.com",
            ProviderUsageQueryTemplate::Custom,
        )
        .expect_err("remote HTTP must fail");

        assert!(error.to_string().contains("只允许 HTTPS"));
    }

    #[tokio::test]
    async fn configured_usage_query_does_not_follow_redirects() {
        use axum::{
            http::{header::LOCATION, StatusCode},
            routing::get,
            Json, Router,
        };

        let app = Router::new()
            .route(
                "/start",
                get(|| async { (StatusCode::FOUND, [(LOCATION, "/final")]) }),
            )
            .route(
                "/final",
                get(|| async { Json(serde_json::json!({ "remaining": 100 })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::Custom,
            base_url: format!("http://{address}"),
            script: r#"({
  request: { url: "{{baseUrl}}/start", method: "GET" },
  extractor: function (response) { return response; }
})"#
            .to_string(),
            timeout_seconds: 10,
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");

        let error = fetch_configured_usage(&client, &query, &UsageQueryCredentials::default())
            .await
            .expect_err("redirect must not be followed");

        assert!(error.to_string().contains("302 Found"));
    }

    #[tokio::test]
    async fn configured_usage_query_rejects_oversized_responses() {
        use axum::{routing::get, Json, Router};

        let app = Router::new().route(
            "/large",
            get(|| async {
                Json(serde_json::json!({
                    "payload": "x".repeat(USAGE_RESPONSE_LIMIT_BYTES)
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::Custom,
            base_url: format!("http://{address}"),
            script: r#"({
  request: { url: "{{baseUrl}}/large", method: "GET" },
  extractor: function (response) { return response; }
})"#
            .to_string(),
            timeout_seconds: 10,
        };

        let error = fetch_configured_usage(
            &reqwest::Client::new(),
            &query,
            &UsageQueryCredentials::default(),
        )
        .await
        .expect_err("oversized response must fail");

        assert!(error.to_string().contains("超过 1 MiB 限制"));
    }

    #[tokio::test]
    async fn configured_new_api_query_sends_user_credentials_to_self_endpoint() {
        use axum::{
            extract::Request, http::StatusCode, response::IntoResponse, routing::get, Json, Router,
        };

        let app = Router::new().route(
            "/api/user/self",
            get(|request: Request| async move {
                let headers = request.headers();
                let authorized = headers
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer access-test");
                let user_matches = headers
                    .get("New-Api-User")
                    .and_then(|value| value.to_str().ok())
                    == Some("user-test");
                if !authorized || !user_matches {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(serde_json::json!({
                    "success": true,
                    "data": {
                        "group": "default",
                        "quota": 1_000_000,
                        "used_quota": 500_000
                    }
                }))
                .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::NewApi,
            base_url: format!("http://{address}/v1/responses"),
            script: usage_query_preset(ProviderUsageQueryTemplate::NewApi),
            timeout_seconds: 10,
        };
        let credentials = UsageQueryCredentials {
            access_token: Some("access-test".to_string()),
            user_id: Some("user-test".to_string()),
            ..UsageQueryCredentials::default()
        };

        let response = fetch_configured_usage(&reqwest::Client::new(), &query, &credentials)
            .await
            .expect("query succeeds");

        assert_eq!(response["remaining"], 2.0);
        assert_eq!(response["used"], 1.0);
    }

    #[tokio::test]
    async fn configured_openrouter_query_uses_credits_endpoint() {
        use axum::{
            extract::Request, http::StatusCode, response::IntoResponse, routing::get, Json, Router,
        };

        let app = Router::new().route(
            "/api/v1/credits",
            get(|request: Request| async move {
                let authorized = request
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer sk-or-test");
                if !authorized {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(serde_json::json!({
                    "data": {
                        "total_credits": 10.0,
                        "total_usage": 2.5
                    }
                }))
                .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        let query = codex_companion_core::ProviderUsageQuery {
            template: ProviderUsageQueryTemplate::OpenRouter,
            base_url: format!("http://{address}/api/v1"),
            script: usage_query_preset(ProviderUsageQueryTemplate::OpenRouter),
            timeout_seconds: 10,
        };
        let credentials = UsageQueryCredentials {
            api_key: Some("sk-or-test".to_string()),
            ..UsageQueryCredentials::default()
        };

        let response = fetch_configured_usage(&reqwest::Client::new(), &query, &credentials)
            .await
            .expect("query succeeds");

        assert_eq!(response["remaining"], 7.5);
        assert_eq!(response["used"], 2.5);
        assert_eq!(response["total"], 10.0);
        assert_eq!(response["planName"], "OpenRouter");
    }

    #[tokio::test]
    async fn configured_usage_test_rejects_unknown_provider_ids() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = codex_companion_core::ConfigStore::new(temp.path().join("config.json"));
        let credential_path = store.data_dir().join("auth/usage-queries/unknown.json");
        std::fs::create_dir_all(credential_path.parent().expect("parent")).expect("directory");
        std::fs::write(&credential_path, r#"{"api_key":"secret"}"#).expect("credentials");
        let input = ProviderUsageQueryTestInput {
            provider_id: Some("unknown".to_string()),
            provider_base_url: "https://api.example.com".to_string(),
            provider_api_key: None,
            usage_query: crate::types::ProviderUsageQueryUpdate {
                enabled: true,
                template: ProviderUsageQueryTemplate::General,
                base_url: None,
                script: Some(usage_query_preset(ProviderUsageQueryTemplate::General)),
                timeout_seconds: 10,
                api_key: None,
                access_token: None,
                user_id: None,
            },
        };

        let error = test_configured_usage_query(&store, input)
            .await
            .expect_err("unknown provider must fail");

        assert!(error.to_string().contains("unknown provider"));
        assert!(credential_path.exists());
    }

    #[test]
    fn parses_usage_windows_with_rate_limits() {
        let usage = serde_json::from_value::<UsageResponse>(serde_json::json!({
            "plan_type": "team",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 30,
                    "limit_window_seconds": 18000,
                    "reset_at": 1780800000
                },
                "secondary_window": {
                    "used_percent": 23,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 3600
                }
            }
        }))
        .expect("usage");
        let mut account = ProviderAccountInfo::default();
        apply_usage_to_account(&mut account, usage);
        assert_eq!(account.subscription_type.as_deref(), Some("TEAM"));
        assert_eq!(account.subscription_status.as_deref(), Some("可用"));
        assert_eq!(account.quota_windows.len(), 2);
        assert_eq!(account.quota_windows[0].label, "5h");
        assert_eq!(account.quota_windows[0].remaining_percent, 70.0);
        assert_eq!(account.quota_windows[1].label, "Week");
        assert_eq!(account.quota_windows[1].remaining_percent, 77.0);
        assert_eq!(account.quota_percent, Some(70.0));
        assert_eq!(account.quota_label.as_deref(), Some("5h 70% / Week 77%"));
    }

    #[test]
    fn parses_free_plan_and_model_specific_windows() {
        let usage = serde_json::from_value::<UsageResponse>(serde_json::json!({
            "plan_type": "free",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 25,
                    "limit_window_seconds": 2592000,
                    "reset_at": 1780800000
                }
            },
            "additional_rate_limits": [{
                "limit_name": "gpt-5.3-codex-spark",
                "metered_feature": "codex_spark",
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 40,
                        "limit_window_seconds": 18000
                    },
                    "secondary_window": {
                        "used_percent": 60,
                        "limit_window_seconds": 604800
                    }
                }
            }]
        }))
        .expect("usage");

        let mut account = ProviderAccountInfo::default();
        apply_usage_to_account(&mut account, usage);
        let windows = account.quota_windows.clone();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label, "30d");
        assert_eq!(windows[0].remaining_percent, 75.0);
        assert_eq!(windows[1].label, "GPT 5.3 Codex Spark 5h");
        assert_eq!(windows[2].label, "GPT 5.3 Codex Spark Week");
        assert_eq!(account.quota_percent, Some(75.0));
        assert_eq!(account.quota_label.as_deref(), Some("30d 75%"));
    }

    #[test]
    fn parses_official_plan_variants_with_nullable_additional_limits() {
        for plan_type in ["team", "k12team", "plus", "pro", "free"] {
            let usage = serde_json::from_value::<UsageResponse>(serde_json::json!({
                "plan_type": plan_type,
                "rate_limit": null,
                "code_review_rate_limit": null,
                "additional_rate_limits": null
            }))
            .expect("usage");

            let mut account = ProviderAccountInfo::default();
            apply_usage_to_account(&mut account, usage);

            assert_eq!(
                account.subscription_type.as_deref(),
                Some(plan_type.to_ascii_uppercase().as_str())
            );
            assert_eq!(account.subscription_status.as_deref(), Some("可用"));
            assert!(account.quota_windows.is_empty());
        }
    }

    #[test]
    fn parses_account_check_profile() {
        let value = serde_json::json!({
            "accounts": [{
                "id": "acct-1",
                "name": "035611",
                "structure": "team",
                "plan_type": "team",
                "subscription_active_until": "2026-07-06T13:27:00Z"
            }]
        });
        let profile = parse_account_profile(&value, Some("acct-1"));
        assert_eq!(profile.account_id.as_deref(), Some("acct-1"));
        assert_eq!(profile.name.as_deref(), Some("035611"));
        assert_eq!(profile.structure.as_deref(), Some("team"));
        assert_eq!(profile.plan_type.as_deref(), Some("team"));
        assert_eq!(
            profile.subscription_active_until.as_deref(),
            Some("2026-07-06T13:27:00Z")
        );
    }

    #[test]
    fn parses_cockpit_account_and_entitlement_profile() {
        let value = serde_json::json!({
            "account_ordering": ["personal", "school"],
            "accounts": {
                "personal": {
                    "account": {
                        "account_id": "acct-free",
                        "name": "person@example.test",
                        "structure": "personal"
                    },
                    "entitlement": {
                        "subscription_plan": "free",
                        "expires_at": "2026-08-01T00:00:00Z"
                    }
                },
                "school": {
                    "account": {
                        "account_id": "acct-school",
                        "name": "K12 Workspace",
                        "structure": "workspace"
                    },
                    "entitlement": {
                        "subscription_plan": "k12team",
                        "expires_at": "2027-07-01T00:00:00Z"
                    }
                }
            }
        });

        let selected = parse_account_profile(&value, Some("acct-school"));
        assert_eq!(selected.account_id.as_deref(), Some("acct-school"));
        assert_eq!(selected.name.as_deref(), Some("K12 Workspace"));
        assert_eq!(selected.structure.as_deref(), Some("workspace"));
        assert_eq!(selected.plan_type.as_deref(), Some("k12team"));
        assert_eq!(
            selected.subscription_active_until.as_deref(),
            Some("2027-07-01T00:00:00Z")
        );

        let ordered = parse_account_profile(&value, None);
        assert_eq!(ordered.account_id.as_deref(), Some("acct-free"));
        assert_eq!(ordered.plan_type.as_deref(), Some("free"));
    }

    #[test]
    fn parses_new_api_usage() {
        let value = serde_json::json!({
            "usage": {
                "total_granted": 1000,
                "total_used": 250,
                "total_available": 750,
                "expires_at": 1780800000,
                "summary_display": "750 / 1000"
            }
        });
        let mut account = ProviderAccountInfo::default();
        apply_api_key_usage_to_account(&mut account, &value);
        assert_eq!(account.usage_total, Some(1000.0));
        assert_eq!(account.usage_used, Some(250.0));
        assert_eq!(account.usage_available, Some(750.0));
        assert_eq!(account.quota_percent, Some(75.0));
        assert_eq!(account.quota_label.as_deref(), Some("750 / 1000"));
        assert_eq!(account.quota_windows.len(), 1);
    }

    #[test]
    fn parses_openrouter_key_usage() {
        let value = serde_json::json!({
            "data": {
                "usage": 25,
                "limit": 100,
                "limit_remaining": 75
            }
        });
        let mut account = ProviderAccountInfo::default();
        apply_api_key_usage_to_account(&mut account, &value);
        assert_eq!(account.usage_total, Some(100.0));
        assert_eq!(account.usage_used, Some(25.0));
        assert_eq!(account.usage_available, Some(75.0));
        assert_eq!(account.quota_percent, Some(75.0));
    }

    #[test]
    fn unlimited_api_key_usage_does_not_expose_negative_remaining_quota() {
        let value = serde_json::json!({
            "code": true,
            "data": {
                "total_granted": 12_456_524,
                "total_used": 13_077_025,
                "total_available": -620_501,
                "unlimited_quota": true
            }
        });
        let mut account = ProviderAccountInfo::default();

        apply_api_key_usage_to_account(&mut account, &value);

        assert_eq!(account.subscription_status.as_deref(), Some("可用"));
        assert_eq!(account.quota_label.as_deref(), Some("不限量"));
        assert_eq!(account.quota_percent, Some(100.0));
        assert!(account.quota_windows.is_empty());
        assert_eq!(account.usage_total, None);
        assert_eq!(account.usage_used, Some(13_077_025.0));
        assert_eq!(account.usage_available, None);
    }

    #[test]
    fn parses_public_key_usage_with_wallet_balance() {
        let value = serde_json::json!({
            "mode": "wallet",
            "planName": "标准",
            "balance": 6.42,
            "remaining": 6.42,
            "usage": {
                "today": {
                    "requests": 234,
                    "total_tokens": 20910000,
                    "actual_cost": 1.23
                }
            }
        });
        let mut account = ProviderAccountInfo::default();
        apply_api_key_usage_to_account(&mut account, &value);
        assert_eq!(account.subscription_type.as_deref(), Some("标准"));
        assert_eq!(account.subscription_status.as_deref(), Some("可用"));
        assert_eq!(account.usage_available, Some(6.42));
        assert_eq!(account.quota_label.as_deref(), Some("账户余额"));
        assert_eq!(account.quota_percent, None);
        assert!(account.quota_windows.is_empty());
    }

    #[test]
    fn parses_public_key_quota_windows() {
        let value = serde_json::json!({
            "mode": "quota_limited",
            "status": "active",
            "quota": {
                "limit": 100.0,
                "used": 25.0,
                "remaining": 75.0
            },
            "rate_limits": [
                { "window": "5h", "limit": 50.0, "used": 10.0, "reset_at": 1780800000 },
                { "window": "7d", "limit": 100.0, "used": 30.0 }
            ]
        });
        let mut account = ProviderAccountInfo::default();
        apply_api_key_usage_to_account(&mut account, &value);
        assert_eq!(account.subscription_status.as_deref(), Some("可用"));
        assert_eq!(account.usage_total, Some(100.0));
        assert_eq!(account.usage_used, Some(25.0));
        assert_eq!(account.usage_available, Some(75.0));
        assert_eq!(account.quota_percent, Some(75.0));
        assert_eq!(account.quota_label.as_deref(), Some("剩余额度"));
    }

    #[test]
    fn parses_new_api_camel_case_quota_fields() {
        let value = serde_json::json!({
            "data": {
                "quotaLimit": 200.0,
                "quotaRemaining": 50.0,
                "accessUntil": 1_800_000_000
            }
        });
        let mut account = ProviderAccountInfo::default();
        apply_api_key_usage_to_account(&mut account, &value);

        assert_eq!(account.usage_total, Some(200.0));
        assert_eq!(account.usage_available, Some(50.0));
        assert_eq!(account.quota_percent, Some(25.0));
        assert!(account.valid_until.is_some());
    }

    #[test]
    fn generates_provider_specific_usage_endpoints() {
        let endpoints = api_usage_endpoints("https://openrouter.ai/api/v1");
        assert_eq!(
            endpoints.first().map(String::as_str),
            Some("https://openrouter.ai/api/v1/auth/key")
        );
        assert!(endpoints.contains(&"https://openrouter.ai/api/usage/token".to_string()));

        let endpoints = api_usage_endpoints("https://new-api.example.com/v1");
        assert_eq!(
            endpoints.first().map(String::as_str),
            Some("https://new-api.example.com/v1/usage?days=30")
        );
        assert!(endpoints.contains(&"https://new-api.example.com/api/usage/token".to_string()));

        let endpoints = api_usage_endpoints("https://cn.pptoken.cc/v1");
        assert_eq!(
            endpoints.first().map(String::as_str),
            Some("https://cn.pptoken.cc/v1/usage?days=30")
        );
        assert!(endpoints.contains(&"https://cn.pptoken.cc/api/usage/token/".to_string()));
    }

    #[test]
    fn non_openai_api_key_providers_probe_usage() {
        let mut provider =
            provider_config("https://api.openai.com/v1", ProviderKind::OpenAiCompatible);
        assert!(!provider_supports_api_key_usage(&provider));

        provider.base_url = "https://openrouter.ai/api/v1".to_string();
        assert!(provider_supports_api_key_usage(&provider));

        provider.base_url = "https://relay.example.com/v1".to_string();
        assert!(provider_supports_api_key_usage(&provider));

        provider.kind = ProviderKind::RelayProvider;
        assert!(provider_supports_api_key_usage(&provider));
    }

    fn provider_config(base_url: &str, kind: ProviderKind) -> ProviderConfig {
        ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind,
            base_url: base_url.to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: std::collections::BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: 60,
            account: None,
        }
    }
}
