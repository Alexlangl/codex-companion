use crate::events::{append_event, record_health_success, update_health};
use crate::state::{apply_group_policy, RelayState};
use crate::upstream::{
    normalize_official_input_item_ids, response_event_has_visible_output, semantic_failure_message,
};
use crate::websocket_audit::WebSocketRequestAudit;
use axum::{
    extract::{ws::Message as ClientMessage, State, WebSocketUpgrade},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use codex_companion_core::{
    ApiClient, HealthStatusKind, ProviderConfig, ProviderKind, COMPANION_RELAY_BEARER_TOKEN,
};
use codex_companion_health::{
    classify_failure, is_request_size_failure, mark_failure, normalize_expired_cooldown,
    repair_legacy_auth_misclassification, FailureClassification,
};
use codex_companion_provider::{
    ensure_agent_identity_authorization,
    ensure_codex_auth_snapshot_with_status_detailed_with_client, provider_uses_agent_identity,
    provider_uses_codex_oauth, refresh_codex_auth_snapshot_after_unauthorized_detailed_with_client,
    resolve_auth_token, selected_providers_for_group, CodexOAuthError,
};
use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message as UpstreamMessage},
    WebSocketStream,
};

const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_PREFLIGHT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const WEBSOCKET_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const WEBSOCKET_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const WEBSOCKET_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);
const HEARTBEAT_PAYLOAD: &[u8] = b"companion-liveness";
const MAX_WEBSOCKET_PREFLIGHT_MESSAGES: usize = 128;
const MAX_WEBSOCKET_PREFLIGHT_BYTES: usize = 1024 * 1024;

type UpstreamWebSocket = WebSocketStream<reqwest::Upgraded>;

#[cfg(test)]
use tokio_tungstenite::connect_async;
type UpstreamSink = SplitSink<UpstreamWebSocket, UpstreamMessage>;
type UpstreamStream = SplitStream<UpstreamWebSocket>;
type ClientWebSocket = axum::extract::ws::WebSocket;
type ClientSink = SplitSink<ClientWebSocket, ClientMessage>;

/// Keeps the credential that established the current upstream socket. A
/// WebSocket can report authorization failures after a successful HTTP
/// handshake, so reconnect logic must refresh the token that was actually
/// rejected rather than whatever happens to be in the auth file later.
struct ConnectedWebSocket {
    websocket: UpstreamWebSocket,
    oauth_access_token: Option<String>,
    permit: std::sync::Arc<crate::account_concurrency::AccountPermit>,
}

pub(crate) async fn responses_websocket(
    State(mut state): State<RelayState>,
    websocket: WebSocketUpgrade,
    headers: HeaderMap,
) -> Response {
    let api_client = match authenticate_websocket_client(&state, &headers) {
        Ok(api_client) => api_client,
        Err(error) => return error.into_response(),
    };
    // Codex also caches provider capabilities in running sessions. Refusing
    // the upgrade with 426 activates its immediate, session-scoped HTTP
    // fallback; 503 instead consumes its entire WebSocket reconnect budget.
    // Decide before filtering out HTTP-only providers, or a mixed group would
    // silently become an official-only group for the lifetime of the socket.
    match websocket_group_requires_http(&state) {
        Ok(true) => {
            return (
                StatusCode::UPGRADE_REQUIRED,
                "This group requires HTTP Responses transport for provider fallback.",
            )
                .into_response();
        }
        Ok(false) => {}
        Err(message) => return (StatusCode::BAD_GATEWAY, message).into_response(),
    }
    let client_id = api_client.as_ref().map(|client| client.id.clone());
    let allowed_models = api_client
        .map(|api_client| api_client.allowed_models)
        .unwrap_or_default();
    state.websocket_session_headers = headers.clone();
    let lite = headers.contains_key(crate::responses_lite::HEADER);
    let session_id = websocket_session_id(&headers);
    let preferred_provider = session_id.as_deref().and_then(|session_id| {
        state
            .api_service
            .session_provider_preference(&session_id)
            .ok()
            .flatten()
    });
    let candidates = match websocket_candidates(&state, preferred_provider.as_deref()) {
        Ok(candidates) if !candidates.is_empty() => candidates,
        Ok(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "当前分组没有配置 Responses WebSocket 的可用账号",
            )
                .into_response()
        }
        Err(message) => return (StatusCode::BAD_GATEWAY, message).into_response(),
    };
    let (candidate_index, provider, upstream) = match connect_candidate_websocket_from(
        &state,
        &candidates,
        0,
        None,
        &mut None,
        preferred_provider.as_deref(),
        true,
    )
    .await
    {
        Ok(connected) => connected,
        Err(error) => {
            return (
                if error.starts_with("account_concurrency_") {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::BAD_GATEWAY
                },
                error,
            )
                .into_response()
        }
    };
    let provider_id = provider.id.clone();
    let bridge_state = state.clone();
    let mut response = websocket
        .max_frame_size(64 * 1024 * 1024)
        .max_message_size(128 * 1024 * 1024)
        .on_upgrade(move |client| {
            bridge_websocket(
                client,
                bridge_state,
                candidates,
                candidate_index,
                provider,
                upstream,
                allowed_models,
                client_id,
                session_id,
                lite,
            )
        })
        .into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&provider_id) {
        response
            .headers_mut()
            .insert("x-codex-companion-provider", value);
    }
    response
}

#[derive(Debug)]
struct WebSocketAuthError {
    status: StatusCode,
    message: String,
}

impl WebSocketAuthError {
    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: message.into(),
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: message.into(),
        }
    }
}

impl IntoResponse for WebSocketAuthError {
    fn into_response(self) -> Response {
        (self.status, self.message).into_response()
    }
}

fn authenticate_websocket_client(
    state: &RelayState,
    headers: &HeaderMap,
) -> Result<Option<ApiClient>, WebSocketAuthError> {
    let config = state
        .store
        .load()
        .map_err(|error| WebSocketAuthError::internal(error.to_string()))?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
        })
        .filter(|value| !value.is_empty());
    let api_client = token
        .map(|token| state.api_service.authenticate(token))
        .transpose()
        .map_err(|error| WebSocketAuthError::internal(error.to_string()))?
        .flatten();
    let trusted_local_codex = !state.enforce_api_key
        && !headers.contains_key(header::ORIGIN)
        && token == Some(COMPANION_RELAY_BEARER_TOKEN);
    if trusted_local_codex {
        return Ok(None);
    }
    if api_client.is_none()
        && (config.relay.require_api_key
            || state.enforce_api_key
            || headers.contains_key(header::ORIGIN))
    {
        return Err(WebSocketAuthError::unauthorized(
            "WebSocket API key 无效或缺失",
        ));
    }
    Ok(api_client)
}

fn websocket_group_requires_http(state: &RelayState) -> Result<bool, String> {
    let config = state.store.load().map_err(|error| error.to_string())?;
    let group = config
        .groups
        .get(&config.relay.active_group_id)
        .ok_or_else(|| "当前分组不存在".to_string())?;
    let selected = selected_providers_for_group(&config, group);
    Ok(selected
        .iter()
        .any(|provider| effective_websocket_url(provider).is_none()))
}

fn websocket_candidates(
    state: &RelayState,
    preferred_provider: Option<&str>,
) -> Result<Vec<ProviderConfig>, String> {
    let mut config = state.store.load().map_err(|error| error.to_string())?;
    if normalize_websocket_health(&mut config) {
        let _ = state.store.update(|current| {
            normalize_websocket_health(current);
            Ok(())
        });
    }
    let group = config
        .groups
        .get(&config.relay.active_group_id)
        .ok_or_else(|| "当前分组不存在".to_string())?;
    let mut selected = selected_providers_for_group(&config, group)
        .into_iter()
        .filter(|provider| provider.enabled && effective_websocket_url(provider).is_some())
        .collect::<Vec<_>>();
    if let Some(preferred) = preferred_provider
        .filter(|provider_id| {
            group
                .provider_order
                .iter()
                .any(|candidate| candidate == provider_id)
        })
        .and_then(|provider_id| config.providers.get(provider_id))
        .filter(|provider| {
            provider.enabled
                && effective_websocket_url(provider).is_some()
                && !selected.iter().any(|candidate| candidate.id == provider.id)
        })
    {
        selected.push(preferred.clone());
    }
    Ok(websocket_candidates_from_selected(
        state,
        &config,
        group,
        selected,
        preferred_provider,
    ))
}

fn normalize_websocket_health(config: &mut codex_companion_core::CompanionConfig) -> bool {
    let mut changed = false;
    for (id, health) in &mut config.health {
        changed |= repair_legacy_auth_misclassification(health);
        let previous_status = health.status.clone();
        let previous_cooldown = health.cooldown_until;
        if let Some(provider) = config.providers.get(id) {
            codex_companion_health::normalize_provider_cooldown(&provider.kind, health);
        } else {
            normalize_expired_cooldown(health);
        }
        changed |= health.status != previous_status || health.cooldown_until != previous_cooldown;
    }
    changed
}

fn websocket_candidates_from_selected(
    state: &RelayState,
    config: &codex_companion_core::CompanionConfig,
    group: &codex_companion_core::ProviderGroup,
    selected: Vec<ProviderConfig>,
    preferred_provider: Option<&str>,
) -> Vec<ProviderConfig> {
    // Match HTTP eligibility: cooldowns cannot be bypassed by a small pool.
    let mut candidates = selected
        .into_iter()
        .filter_map(|provider| {
            if codex_companion_core::account_policy_block_reason(
                &config.relay.account_protection,
                &provider,
                None,
                chrono::Utc::now(),
            )
            .is_some()
            {
                return None;
            }
            let health = config.health.get(&provider.id);
            if health.is_some_and(|health| matches!(health.status, HealthStatusKind::AuthFailed)) {
                return None;
            }
            if health.is_none_or(|health| {
                !codex_companion_health::provider_cooldown_active(&provider.kind, health)
            }) {
                return Some(provider);
            }
            None
        })
        .collect::<Vec<_>>();

    apply_group_policy(state, group, &mut candidates);
    if let Some(index) = preferred_provider.and_then(|provider_id| {
        candidates
            .iter()
            .position(|provider| provider.id == provider_id)
    }) {
        let preferred = candidates.remove(index);
        candidates.insert(0, preferred);
    }
    if preferred_provider.is_none() {
        crate::proxy::prioritize_bound_plans(&mut candidates);
    }
    if !group.fallback_enabled {
        candidates.truncate(1);
    }
    if config.relay.retry_budget > 0 {
        candidates.truncate(usize::from(config.relay.retry_budget).saturating_add(1));
    }
    candidates
}

fn websocket_session_id(headers: &HeaderMap) -> Option<String> {
    [
        "session_id",
        "session-id",
        "thread-id",
        "x-session-id",
        "x-amp-thread-id",
        "x-client-request-id",
    ]
    .into_iter()
    .find_map(|header| {
        headers
            .get(header)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

#[derive(Debug, Clone)]
struct WebSocketConnectError {
    message: String,
    status: Option<u16>,
    failure: Option<FailureClassification>,
    retry_after: Option<u64>,
}

impl WebSocketConnectError {
    fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            failure: None,
            retry_after: None,
        }
    }

    fn oauth(error: CodexOAuthError) -> Self {
        let failure = error.failure_classification();
        let status = error.status;
        Self {
            message: error.message,
            status,
            failure: Some(failure),
            retry_after: error.retry_after_seconds,
        }
    }

    fn with_prefix(mut self, prefix: &str) -> Self {
        self.message = format!("{prefix}: {}", self.message);
        self
    }
}

fn forward_session_headers(
    state: &RelayState,
    provider: &ProviderConfig,
    request: &mut tokio_tungstenite::tungstenite::http::Request<()>,
) {
    let mut headers = HeaderMap::new();
    for key in [
        "session-id",
        "session_id",
        "thread-id",
        "thread_id",
        "x-session-id",
        "x-amp-thread-id",
    ] {
        if let Some(value) = state.websocket_session_headers.get(key) {
            headers.insert(key, value.clone());
        }
    }
    crate::session_identity::headers(provider, &mut headers, session_mapping_enabled(state));
    request.headers_mut().extend(headers);
}
fn session_mapping_enabled(state: &RelayState) -> bool {
    state
        .store
        .load()
        .map(|c| c.relay.map_session_ids)
        .unwrap_or(true)
}

#[cfg(test)]
async fn connect_provider_websocket(
    state: &RelayState,
    provider: &ProviderConfig,
) -> Result<ConnectedWebSocket, WebSocketConnectError> {
    connect_provider_websocket_with_options(state, provider, true, None).await
}

async fn connect_provider_websocket_with_options(
    state: &RelayState,
    provider: &ProviderConfig,
    retry_oauth_handshake_unauthorized: bool,
    existing_permit: Option<std::sync::Arc<crate::account_concurrency::AccountPermit>>,
) -> Result<ConnectedWebSocket, WebSocketConnectError> {
    let config = state
        .store
        .load()
        .map_err(|e| WebSocketConnectError::message(e.to_string()))?;
    let policy = &config.relay.account_protection;
    let permit = match existing_permit {
        Some(permit) => permit,
        None => state
            .account_concurrency
            .acquire(
                provider,
                codex_companion_core::account_concurrency_limit(policy, provider),
                policy.account_concurrency_wait_ms,
            )
            .await
            .map_err(WebSocketConnectError::message)?,
    };
    if !websocket_provider_available(state, provider, None) {
        return Err(WebSocketConnectError::message("account_policy_unavailable"));
    }
    let provider_client = state
        .provider_client(provider)
        .map_err(WebSocketConnectError::message)?;
    let mut agent_task_id = None;
    let mut official_oauth = false;
    let mut chatgpt_account_id = provider
        .account
        .as_ref()
        .and_then(|account| account.account_id.clone())
        .filter(|account_id| !account_id.trim().is_empty());
    let mut authorization = if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        Some(format!(
            "Bearer {}",
            codex_companion_provider::chatgpt_plan::ensure_plan_access_with_client(
                provider,
                &provider_client
            )
            .await
            .map_err(WebSocketConnectError::message)?
        ))
    } else if provider.kind == ProviderKind::OfficialCodex {
        if provider_uses_agent_identity(provider) {
            let auth = ensure_agent_identity_authorization(&provider_client, provider, None)
                .await
                .map_err(|error| WebSocketConnectError::message(error.to_string()))?;
            agent_task_id = Some(auth.task_id);
            Some(auth.header)
        } else if provider_uses_codex_oauth(provider) {
            official_oauth = true;
            let (auth, _) = ensure_codex_auth_snapshot_with_status_detailed_with_client(
                provider,
                &provider_client,
            )
            .await
            .map_err(WebSocketConnectError::oauth)?;
            chatgpt_account_id = auth.account_id.or(chatgpt_account_id);
            Some(format!("Bearer {}", auth.access_token))
        } else {
            resolve_auth_token(provider).map(|token| format!("Bearer {token}"))
        }
    } else {
        resolve_auth_token(provider).map(|token| format!("Bearer {token}"))
    };
    let mut request = websocket_request_with_account_id(
        provider,
        authorization.as_deref(),
        chatgpt_account_id.as_deref(),
    )
    .map_err(WebSocketConnectError::message)?;
    forward_session_headers(state, provider, &mut request);
    let websocket = match connect_provider_socket(state, provider, request).await {
        Ok(websocket) => websocket,
        Err(error)
            if error.status == Some(StatusCode::UNAUTHORIZED.as_u16())
                && agent_task_id.is_some() =>
        {
            let auth = ensure_agent_identity_authorization(
                &provider_client,
                provider,
                agent_task_id.as_deref(),
            )
            .await
            .map_err(|error| WebSocketConnectError::message(error.to_string()))?;
            let mut request = websocket_request_with_account_id(
                provider,
                Some(&auth.header),
                chatgpt_account_id.as_deref(),
            )
            .map_err(WebSocketConnectError::message)?;
            forward_session_headers(state, provider, &mut request);
            connect_provider_socket(state, provider, request)
                .await
                .map_err(|error| error.with_prefix("WebSocket task 恢复后仍连接失败"))?
        }
        Err(error)
            if error.status == Some(StatusCode::UNAUTHORIZED.as_u16())
                && official_oauth
                && retry_oauth_handshake_unauthorized =>
        {
            let Some(access_token) = authorization
                .as_deref()
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Err(error);
            };
            let auth = refresh_codex_auth_snapshot_after_unauthorized_detailed_with_client(
                provider,
                access_token,
                &provider_client,
            )
            .await
            .map_err(WebSocketConnectError::oauth)
            .map_err(|refresh_error| refresh_error.with_prefix("OAuth 401 后刷新失败"))?;
            chatgpt_account_id = auth.account_id.or(chatgpt_account_id);
            authorization = Some(format!("Bearer {}", auth.access_token));
            let mut request = websocket_request_with_account_id(
                provider,
                authorization.as_deref(),
                chatgpt_account_id.as_deref(),
            )
            .map_err(WebSocketConnectError::message)?;
            forward_session_headers(state, provider, &mut request);
            connect_provider_socket(state, provider, request)
                .await
                .map_err(|error| error.with_prefix("OAuth 刷新后仍连接失败"))?
        }
        Err(error) => return Err(error),
    };
    let oauth_access_token = official_oauth
        .then(|| {
            authorization
                .as_deref()
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .flatten();
    Ok(ConnectedWebSocket {
        websocket,
        oauth_access_token,
        permit,
    })
}

async fn connect_provider_socket(
    state: &RelayState,
    provider: &ProviderConfig,
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<UpstreamWebSocket, WebSocketConnectError> {
    let client = codex_companion_core::runtime_preferences::provider_http_client_builder(
        &state.store,
        &provider.id,
    )
    .map_err(|e| WebSocketConnectError::message(e.to_string()))?
    .http1_only()
    .redirect(reqwest::redirect::Policy::none())
    .build()
    .map_err(|_| WebSocketConnectError::message("无法创建账号 WebSocket 客户端"))?;
    tokio::time::timeout(
        WEBSOCKET_CONNECT_TIMEOUT,
        connect_websocket_observed(request, &client, Some((&state.store, provider))),
    )
    .await
    .map_err(|_| WebSocketConnectError::message("WebSocket 连接超时"))?
}

#[cfg(test)]
async fn connect_websocket_with_client(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    client: &reqwest::Client,
) -> Result<UpstreamWebSocket, WebSocketConnectError> {
    connect_websocket_observed(request, client, None).await
}

async fn connect_websocket_observed(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
    client: &reqwest::Client,
    observer: Option<(&codex_companion_core::ConfigStore, &ProviderConfig)>,
) -> Result<UpstreamWebSocket, WebSocketConnectError> {
    // Use the same proxy discovery as HTTP requests, including macOS system
    // proxies. connect_async opens a direct TCP socket and ignores them.
    let (parts, _) = request.into_parts();
    let mut url = url::Url::parse(&parts.uri.to_string())
        .map_err(|_| WebSocketConnectError::message("WebSocket URL 无效"))?;
    let scheme = match url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err(WebSocketConnectError::message("WebSocket URL 协议无效")),
    };
    url.set_scheme(scheme)
        .map_err(|_| WebSocketConnectError::message("WebSocket URL 无效"))?;
    let expected_accept = parts
        .headers
        .get("sec-websocket-key")
        .map(|key| tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes()))
        .ok_or_else(|| WebSocketConnectError::message("WebSocket 握手缺少密钥"))?;
    let response = client
        .get(url)
        .headers(parts.headers)
        .send()
        .await
        .map_err(|error| {
            WebSocketConnectError::message(format!("WebSocket 连接失败: {}", error.without_url()))
        })?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                codex_companion_health::retry_after_seconds(value, chrono::Utc::now())
            });
        return Err(WebSocketConnectError {
            message: format!("WebSocket 连接失败: HTTP {status}"),
            status: Some(status.as_u16()),
            failure: None,
            retry_after,
        });
    }
    if let Some((store, provider)) = observer {
        if let Some(observation) =
            codex_companion_core::quota_observation::QuotaObservation::from_headers(
                response.headers(),
            )
        {
            let _ = codex_companion_core::quota_observation::record_observation(
                store,
                provider,
                &observation,
            );
        }
    }
    let headers = response.headers();
    let valid_upgrade = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let valid_connection = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    if !valid_upgrade
        || !valid_connection
        || headers
            .get("sec-websocket-accept")
            .and_then(|v| v.to_str().ok())
            != Some(expected_accept.as_str())
        || headers.contains_key("sec-websocket-extensions")
        || headers.contains_key("sec-websocket-protocol")
    {
        return Err(WebSocketConnectError::message("WebSocket 握手响应无效"));
    }
    let stream = response
        .upgrade()
        .await
        .map_err(|_| WebSocketConnectError::message("WebSocket 协议升级失败"))?;
    Ok(WebSocketStream::from_raw_socket(
        stream,
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await)
}

#[cfg(test)]
async fn connect_candidate_websocket(
    state: &RelayState,
    candidates: Vec<ProviderConfig>,
) -> Result<(ProviderConfig, UpstreamWebSocket), String> {
    let (_, provider, upstream) =
        connect_candidate_websocket_from(state, &candidates, 0, None, &mut None, None, true)
            .await?;
    Ok((provider, upstream.websocket))
}

async fn connect_candidate_websocket_from(
    state: &RelayState,
    candidates: &[ProviderConfig],
    start_index: usize,
    replay: Option<&ClientMessage>,
    audit: &mut Option<WebSocketRequestAudit>,
    preferred_provider: Option<&str>,
    send_replay: bool,
) -> Result<(usize, ProviderConfig, ConnectedWebSocket), String> {
    let mut last_error = None;
    let mut remaining = candidates
        .iter()
        .skip(start_index)
        .cloned()
        .collect::<Vec<_>>();
    while !remaining.is_empty() {
        remaining.retain(|p| {
            websocket_provider_available(state, p, replay)
                && !(codex_companion_provider::chatgpt_plan::is_chatgpt_plan(p)
                    && replay.is_some_and(|f| frame_previous_response(f).is_some()))
        });
        if remaining.is_empty() {
            break;
        }
        let config = state.store.load().map_err(|e| e.to_string())?;
        let policy = &config.relay.account_protection;
        let waiting = if preferred_provider == Some(remaining[0].id.as_str()) {
            &remaining[..1]
        } else {
            &remaining[..]
        };
        let (selected, permit) = state
            .account_concurrency
            .acquire_any_with_limit(
                waiting,
                |p| codex_companion_core::account_concurrency_limit(policy, p),
                policy.account_concurrency_wait_ms,
                |p| websocket_provider_available(state, p, replay),
            )
            .await
            .map_err(str::to_string)?;
        let selected_provider = remaining.remove(selected);
        let provider = &selected_provider;
        let index = candidates
            .iter()
            .position(|p| p.id == provider.id)
            .expect("candidate exists");
        if let Some(audit) = audit.as_mut() {
            audit.attempt(&provider.id, "fallback");
        }
        match connect_provider_websocket_with_options(state, provider, true, Some(permit)).await {
            Ok(mut upstream) => {
                if !websocket_provider_available(state, provider, replay) {
                    continue;
                }
                if let Some(frame) = replay.filter(|_| send_replay) {
                    if let Err(error) = upstream
                        .websocket
                        .send(client_to_upstream_for_provider(
                            frame.clone(),
                            provider,
                            session_mapping_enabled(state),
                            Some(&state.store),
                        ))
                        .await
                    {
                        let message = format!("WebSocket 重放请求失败: {error}");
                        record_websocket_failure(state, provider, None, None, &message);
                        if let Some(audit) = audit.as_mut() {
                            audit.fail(None, &message);
                        }
                        last_error = Some(message);
                        continue;
                    }
                }
                return Ok((index, provider.clone(), upstream));
            }
            Err(error) => {
                if preferred_provider == Some(provider.id.as_str())
                    && error.message.starts_with("account_concurrency_")
                {
                    return Err(error.message);
                }
                if let Some(seconds) = error.retry_after {
                    update_health(&state.store, &provider.id, |health| {
                        codex_companion_health::extend_cooldown(health, seconds)
                    });
                }
                record_websocket_failure(
                    state,
                    provider,
                    error.status,
                    error.failure,
                    &error.message,
                );
                if let Some(audit) = audit.as_mut() {
                    audit.fail(error.status, &error.message);
                }
                last_error = Some(error.message);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "所有 WebSocket provider 连接失败".to_string()))
}

async fn connect_next_websocket(
    state: &RelayState,
    candidates: &[ProviderConfig],
    current_index: usize,
    attempted: &mut HashSet<usize>,
    replay: Option<&ClientMessage>,
    audit: &mut Option<WebSocketRequestAudit>,
) -> Result<(usize, ProviderConfig, ConnectedWebSocket), String> {
    if replay
        .and_then(frame_json)
        .is_some_and(|value| crate::websocket_history::has_opaque_history(&value))
    {
        return Err("加密历史需要原账号，不能切换到其他账号重放".into());
    }
    let mut last_error = None;
    let mut remaining = (1..=candidates.len())
        .map(|offset| (current_index + offset) % candidates.len())
        .filter(|index| !attempted.contains(index))
        .map(|index| candidates[index].clone())
        .collect::<Vec<_>>();
    while !remaining.is_empty() {
        remaining.retain(|p| {
            websocket_provider_available(state, p, replay)
                && !(codex_companion_provider::chatgpt_plan::is_chatgpt_plan(p)
                    && replay.is_some_and(|f| frame_previous_response(f).is_some()))
        });
        if remaining.is_empty() {
            break;
        }
        let config = state.store.load().map_err(|e| e.to_string())?;
        let policy = &config.relay.account_protection;
        let (selected, permit) = state
            .account_concurrency
            .acquire_any_with_limit(
                &remaining,
                |p| codex_companion_core::account_concurrency_limit(policy, p),
                policy.account_concurrency_wait_ms,
                |p| websocket_provider_available(state, p, replay),
            )
            .await
            .map_err(str::to_string)?;
        let selected_provider = remaining.remove(selected);
        let provider = &selected_provider;
        let index = candidates
            .iter()
            .position(|p| p.id == provider.id)
            .expect("candidate exists");
        attempted.insert(index);
        if let Some(audit) = audit.as_mut() {
            audit.attempt(&provider.id, "fallback");
        }
        match connect_provider_websocket_with_options(state, provider, true, Some(permit)).await {
            Ok(mut upstream) => {
                if !websocket_provider_available(state, provider, replay) {
                    continue;
                }
                if let Some(frame) = replay {
                    if let Err(error) = upstream
                        .websocket
                        .send(client_to_upstream_for_provider(
                            frame.clone(),
                            provider,
                            session_mapping_enabled(state),
                            Some(&state.store),
                        ))
                        .await
                    {
                        let message = format!("WebSocket 重放请求失败: {error}");
                        record_websocket_failure(state, provider, None, None, &message);
                        if let Some(audit) = audit.as_mut() {
                            audit.fail(None, &message);
                        }
                        last_error = Some(message);
                        continue;
                    }
                }
                return Ok((index, provider.clone(), upstream));
            }
            Err(error) => {
                if let Some(seconds) = error.retry_after {
                    update_health(&state.store, &provider.id, |health| {
                        codex_companion_health::extend_cooldown(health, seconds)
                    });
                }
                record_websocket_failure(
                    state,
                    provider,
                    error.status,
                    error.failure,
                    &error.message,
                );
                if let Some(audit) = audit.as_mut() {
                    audit.fail(error.status, &error.message);
                }
                last_error = Some(error.message);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "没有可用于 WebSocket 重试的 provider".to_string()))
}

#[cfg(test)]
fn websocket_request(
    provider: &ProviderConfig,
    authorization: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    websocket_request_with_account_id(provider, authorization, None)
}

// Legacy official imports did not persist a WebSocket URL. Resolve the
// standard Responses endpoint without requiring users to recreate accounts.
// Third-party providers still opt in with an explicit endpoint because many
// Responses-compatible HTTP APIs do not expose a WebSocket transport.
fn effective_websocket_url(provider: &ProviderConfig) -> Option<String> {
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        return Some("wss://api.openai.com/v1/responses".into());
    }
    if let Some(url) = provider
        .websocket_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        return Some(url.to_string());
    }
    if provider.kind != ProviderKind::OfficialCodex {
        return None;
    }
    let mut url = url::Url::parse(&provider.base_url).ok()?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/responses") {
        url.set_path(&format!("{path}/responses"));
    }
    Some(url.to_string())
}

fn websocket_request_with_account_id(
    provider: &ProviderConfig,
    authorization: Option<&str>,
    account_id_override: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    let url = effective_websocket_url(provider)
        .ok_or_else(|| "provider 未配置 websocket_url".to_string())?;
    let azure_api_key = codex_companion_core::provider_uses_azure_api_key(provider);
    if azure_api_key {
        let mut endpoint =
            url::Url::parse(&url).map_err(|_| "Azure WebSocket URL 无效".to_string())?;
        let base =
            url::Url::parse(&provider.base_url).map_err(|_| "Azure Base URL 无效".to_string())?;
        if endpoint.scheme() != "wss" || endpoint.host_str() != base.host_str() {
            return Err("Azure WebSocket 必须使用同一 Azure 资源的 WSS 地址".into());
        }
        endpoint
            .set_scheme("https")
            .map_err(|_| "Azure WebSocket URL 无效".to_string())?;
        codex_companion_core::validate_azure_api_base_url(endpoint.as_str())
            .map_err(|_| "Azure WebSocket URL 无效".to_string())?;
    }
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| format!("WebSocket URL 无效: {error}"))?;
    if let Some(authorization) = authorization {
        let (name, value) = if azure_api_key {
            (
                header::HeaderName::from_static("api-key"),
                authorization
                    .strip_prefix("Bearer ")
                    .unwrap_or(authorization),
            )
        } else {
            (header::AUTHORIZATION, authorization)
        };
        request.headers_mut().insert(
            name,
            HeaderValue::from_str(value).map_err(|_| "WebSocket Authorization 无效".to_string())?,
        );
    }
    if let Some(account_id) = account_id_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            provider
                .account
                .as_ref()
                .and_then(|account| account.account_id.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    {
        request.headers_mut().insert(
            "ChatGPT-Account-Id",
            HeaderValue::from_str(account_id).map_err(|_| "ChatGPT account id 无效".to_string())?,
        );
    }
    if provider.kind == ProviderKind::OfficialCodex {
        request
            .headers_mut()
            .insert("originator", HeaderValue::from_static("codex_cli_rs"));
        if let Some(version) = websocket_client_version(&url) {
            request.headers_mut().insert(
                "version",
                HeaderValue::from_str(version)
                    .map_err(|_| "WebSocket client_version 无效".to_string())?,
            );
        }
    }
    Ok(request)
}

fn websocket_client_version(url: &str) -> Option<&str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "client_version"
            && !value.is_empty()
            && value.len() <= 32
            && value.bytes().any(|byte| byte == b'.')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+')))
        .then_some(value)
    })
}

enum WebSocketBridgeEvent {
    Client(Option<Result<ClientMessage, axum::Error>>),
    Upstream(Option<Result<UpstreamMessage, tokio_tungstenite::tungstenite::Error>>),
    IdleTimeout,
    Heartbeat,
}

// The upgrade hands off both the selected connection and client audit context.
#[allow(clippy::too_many_arguments)]
async fn bridge_websocket(
    client: ClientWebSocket,
    state: RelayState,
    candidates: Vec<ProviderConfig>,
    mut candidate_index: usize,
    mut provider: ProviderConfig,
    upstream: ConnectedWebSocket,
    allowed_models: Vec<String>,
    client_id: Option<String>,
    session_id: Option<String>,
    lite: bool,
) {
    let (mut client_sink, mut client_stream) = client.split();
    let ConnectedWebSocket {
        websocket: upstream,
        mut oauth_access_token,
        permit,
    } = upstream;
    let (upstream_sink, upstream_stream) = upstream.split();
    let mut upstream_sink = Some(upstream_sink);
    let mut upstream_stream = Some(upstream_stream);
    let mut pending = PendingWebSocketResponse::default();
    let mut session_model: Option<String> = None;
    let mut session_tools: Option<Value> = None;
    let mut connection_responses = HashSet::<String>::new();
    let mut continuation_history = crate::websocket_history::ContinuationHistory::default();
    let mut attempted = HashSet::from([candidate_index]);
    let mut request_guard = state.begin_provider_request(&provider.id);
    request_guard.account_permit = Some(permit);
    let mut last_upstream_activity = tokio::time::Instant::now();
    let mut last_transport_activity = last_upstream_activity;
    let mut heartbeat = tokio::time::interval_at(
        last_upstream_activity + WEBSOCKET_HEARTBEAT_INTERVAL,
        WEBSOCKET_HEARTBEAT_INTERVAL,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if let Some(request) = &pending.request {
            let bytes = match request {
                ClientMessage::Text(t) => t.as_bytes(),
                ClientMessage::Binary(b) => b.as_ref(),
                _ => &[],
            };
            if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider) {
                pending.tool_identity.enable_plan_search(bytes);
            } else {
                pending.tool_identity.disable_plan_search();
            }
        }
        let event = if let Some(upstream) = upstream_stream.as_mut() {
            let idle_deadline = pending.request.as_ref().map(|_| {
                let idle_deadline = last_upstream_activity
                    + if pending.visible_output {
                        WEBSOCKET_STREAM_IDLE_TIMEOUT
                    } else {
                        WEBSOCKET_PREFLIGHT_IDLE_TIMEOUT
                    };
                idle_deadline
            });
            let disabled_deadline = tokio::time::Instant::now() + Duration::from_secs(86_400);
            tokio::select! {
                _ = heartbeat.tick() => WebSocketBridgeEvent::Heartbeat,
                client_message = client_stream.next() => WebSocketBridgeEvent::Client(client_message),
                upstream_message = upstream.next() => WebSocketBridgeEvent::Upstream(upstream_message),
                _ = tokio::time::sleep_until(idle_deadline.unwrap_or(disabled_deadline)), if idle_deadline.is_some() => WebSocketBridgeEvent::IdleTimeout,
            }
        } else {
            WebSocketBridgeEvent::Client(client_stream.next().await)
        };

        match event {
            WebSocketBridgeEvent::Client(client_message) => {
                let Some(Ok(message)) = client_message else {
                    break;
                };
                let message = inherit_session_model(message, session_model.as_deref());
                let mut message = inherit_session_tools(message, &mut session_tools, lite);
                let response_create = frame_has_type(&message, "response.create");
                if frame_has_type(&message, "session.update")
                    && !websocket_provider_available(&state, &provider, Some(&message))
                {
                    if client_sink
                        .send(websocket_transport_error_event("会话模型被账号策略禁用"))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                if response_create {
                    let model = frame_model(&message);
                    for candidate in &candidates {
                        crate::account_models::warm_plan_catalog(
                            &state,
                            candidate,
                            model.as_deref(),
                        )
                        .await;
                    }
                    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider) {
                        if frame_previous_response(&message).is_some_and(|id| {
                            upstream_sink.is_none() || !connection_responses.contains(&id)
                        }) {
                            let _ = client_sink
                                .send(websocket_failed_event(
                                    "ChatGPT 套餐续接 ID 不属于当前连接，请发送完整 input 历史",
                                ))
                                .await;
                            continue;
                        }
                    }
                }
                let route_unavailable = response_create
                    && !websocket_provider_available(&state, &provider, Some(&message));
                if response_create && (route_unavailable || upstream_sink.is_none()) {
                    let expanded =
                        frame_json(&message).and_then(|value| continuation_history.expand(value));
                    let usable = expanded
                        .filter(|value| !crate::websocket_history::has_opaque_history(value));
                    if let Some(value) = usable {
                        message = ClientMessage::Text(value.to_string().into());
                    } else {
                        let _ = client_sink.send(websocket_failed_event("原账号不可用且无法安全重建完整历史；请恢复原账号额度，或使用完整明文历史重新发起请求")).await;
                        continue;
                    }
                    if route_unavailable {
                        discard_upstream_connection(&mut upstream_sink, &mut upstream_stream);
                    }
                }
                let starts_tracked_response = response_create && pending.request.is_none();
                if starts_tracked_response {
                    let payload = match &message {
                        ClientMessage::Text(text) => text.as_bytes(),
                        ClientMessage::Binary(bytes) => bytes.as_ref(),
                        _ => &[],
                    };
                    let value = serde_json::from_slice(payload).unwrap_or(Value::Null);
                    pending.audit = Some(WebSocketRequestAudit::new(
                        &state,
                        &value,
                        client_id.as_deref(),
                        session_id.as_deref(),
                    ));
                }
                if let Some(model) = frame_disallowed_model(&message, &allowed_models) {
                    if let Some(audit) = pending.audit.as_mut() {
                        audit.finish(
                            Some(403),
                            "rejected",
                            Some("API client 无权使用所请求的模型"),
                        );
                    }
                    let error = serde_json::json!({
                        "type": "error",
                        "error": {
                            "code": "model_not_allowed",
                            "message": format!("API client 无权使用模型 {model}"),
                        },
                    })
                    .to_string();
                    let _ = client_sink.send(ClientMessage::Text(error.into())).await;
                    break;
                }
                if let Some(model) = frame_model(&message) {
                    session_model = Some(model);
                }
                let response_cancel = frame_has_type(&message, "response.cancel");
                let close = matches!(message, ClientMessage::Close(_));
                if starts_tracked_response {
                    let replay = frame_json(&message)
                        .and_then(|value| continuation_history.expand(value))
                        .map(|value| ClientMessage::Text(value.to_string().into()))
                        .unwrap_or_else(|| message.clone());
                    pending.begin(replay);
                    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider) {
                        let bytes = match &message {
                            ClientMessage::Text(t) => t.as_bytes(),
                            ClientMessage::Binary(b) => b.as_ref(),
                            _ => &[],
                        };
                        pending.tool_identity.enable_plan_search(bytes);
                    }
                    if upstream_sink.is_some() {
                        if let Some(audit) = pending.audit.as_mut() {
                            audit.attempt(&provider.id, "policy");
                        }
                    }
                    attempted.clear();
                    attempted.insert(candidate_index);
                    last_upstream_activity = tokio::time::Instant::now();
                }
                if response_cancel {
                    if pending.preload.is_some() {
                        discard_upstream_connection(&mut upstream_sink, &mut upstream_stream);
                    }
                    pending.clear();
                }
                if response_create && !starts_tracked_response && pending.preload.is_some() {
                    let _ = client_sink
                        .send(websocket_transport_error_event(
                            "历史预载进行中，请等待当前响应或取消后重试",
                        ))
                        .await;
                    continue;
                }
                if close {
                    break;
                }
                if upstream_sink.is_none() {
                    connection_responses.clear();
                    if response_cancel {
                        continue;
                    }
                    match reconnect_websocket_from_start(
                        &state,
                        &candidates,
                        &mut candidate_index,
                        &mut provider,
                        &mut attempted,
                        &mut request_guard,
                        &mut upstream_sink,
                        &mut upstream_stream,
                        &mut oauth_access_token,
                        Some(&message),
                        &mut pending.audit,
                        false,
                    )
                    .await
                    {
                        Ok(()) => {
                            last_upstream_activity = tokio::time::Instant::now();
                            last_transport_activity = last_upstream_activity;
                        }
                        Err(error) => {
                            let detail =
                                format!("无法建立上游 WebSocket 连接以发送客户端帧: {error}");
                            if pending.request.is_some() {
                                if flush_pending_messages(&mut client_sink, &mut pending)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                if client_sink
                                    .send(websocket_failed_event(&detail))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                pending.clear();
                            } else if client_sink
                                .send(websocket_transport_error_event(&detail))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                    }
                }

                let normalized = normalize_client_frame_for_provider(
                    message.clone(),
                    &provider,
                    session_mapping_enabled(&state),
                    Some(&state.store),
                );
                let mut outbound = normalized.clone();
                if starts_tracked_response
                    && !codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider)
                {
                    let bytes = match &normalized {
                        ClientMessage::Text(t) => t.as_bytes(),
                        ClientMessage::Binary(b) => b.as_ref(),
                        _ => &[],
                    };
                    if bytes.len() > crate::websocket_history::MESSAGE_LIMIT {
                        match serde_json::from_slice(bytes)
                            .ok()
                            .map(crate::websocket_history::HistoryPreload::build)
                        {
                            Some(Ok(Some(mut preload))) => {
                                let (frame, _) = preload.next_frame(None);
                                outbound = ClientMessage::Text(frame.to_string().into());
                                pending.replay_blocked = true;
                                pending.preload = Some(preload);
                            }
                            Some(Err(detail)) => {
                                if let Some(audit) = pending.audit.as_mut() {
                                    audit.finish(Some(413), "rejected", Some(detail));
                                }
                                let _ = client_sink.send(websocket_failed_event(detail)).await;
                                pending.clear();
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                let send_result = upstream_sink
                    .as_mut()
                    .expect("upstream sink checked above")
                    .send(client_message_to_upstream(outbound))
                    .await;
                if let Err(error) = send_result {
                    let detail = format!("向上游发送 WebSocket 帧失败: {error}");
                    if let Some(audit) = pending.audit.as_mut() {
                        audit.fail(None, &detail);
                    }
                    discard_upstream_connection(&mut upstream_sink, &mut upstream_stream);
                    let may_replay =
                        pending.can_replay() && (!response_create || starts_tracked_response);
                    if may_replay {
                        if recover_websocket_before_output(
                            &state,
                            &candidates,
                            &mut candidate_index,
                            &mut provider,
                            &mut attempted,
                            &mut pending,
                            &mut request_guard,
                            &mut upstream_sink,
                            &mut upstream_stream,
                            &mut oauth_access_token,
                            None,
                            None,
                            &detail,
                            true,
                        )
                        .await
                        {
                            last_upstream_activity = tokio::time::Instant::now();
                            continue;
                        }
                    } else {
                        record_websocket_failure(&state, &provider, None, None, &detail);
                    }

                    if pending.request.is_none() && !response_cancel {
                        match reconnect_websocket_from_start(
                            &state,
                            &candidates,
                            &mut candidate_index,
                            &mut provider,
                            &mut attempted,
                            &mut request_guard,
                            &mut upstream_sink,
                            &mut upstream_stream,
                            &mut oauth_access_token,
                            Some(&message),
                            &mut pending.audit,
                            true,
                        )
                        .await
                        {
                            Ok(()) => {
                                last_upstream_activity = tokio::time::Instant::now();
                                continue;
                            }
                            Err(retry_error) => {
                                let detail = format!("{detail}; 重新连接失败: {retry_error}");
                                if client_sink
                                    .send(websocket_transport_error_event(&detail))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                        }
                    }

                    if pending.request.is_some() {
                        if flush_pending_messages(&mut client_sink, &mut pending)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if client_sink
                            .send(websocket_failed_event(&detail))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        pending.clear();
                    }
                }
            }
            WebSocketBridgeEvent::Upstream(upstream_message) => {
                let upstream_message = match upstream_message {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => {
                        let detail = format!("读取上游 WebSocket 帧失败: {error}");
                        if !handle_broken_upstream(
                            &state,
                            &candidates,
                            &mut candidate_index,
                            &mut provider,
                            &mut attempted,
                            &mut pending,
                            &mut request_guard,
                            &mut upstream_sink,
                            &mut upstream_stream,
                            &mut oauth_access_token,
                            &mut client_sink,
                            &detail,
                        )
                        .await
                        {
                            break;
                        }
                        last_upstream_activity = tokio::time::Instant::now();
                        continue;
                    }
                    None => {
                        let detail = "上游 WebSocket 在响应完成前断开";
                        if !handle_broken_upstream(
                            &state,
                            &candidates,
                            &mut candidate_index,
                            &mut provider,
                            &mut attempted,
                            &mut pending,
                            &mut request_guard,
                            &mut upstream_sink,
                            &mut upstream_stream,
                            &mut oauth_access_token,
                            &mut client_sink,
                            detail,
                        )
                        .await
                        {
                            break;
                        }
                        last_upstream_activity = tokio::time::Instant::now();
                        continue;
                    }
                };

                last_transport_activity = tokio::time::Instant::now();
                if matches!(&upstream_message, UpstreamMessage::Pong(bytes) if bytes.as_ref() == HEARTBEAT_PAYLOAD)
                {
                    continue;
                }
                if matches!(
                    upstream_message,
                    UpstreamMessage::Ping(_) | UpstreamMessage::Pong(_)
                ) {
                    if client_sink
                        .send(restore_websocket_tools(
                            upstream_message,
                            &pending.tool_identity,
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                if matches!(upstream_message, UpstreamMessage::Frame(_)) {
                    continue;
                }
                if matches!(upstream_message, UpstreamMessage::Close(_)) {
                    let detail = "上游 WebSocket 在响应完成前关闭";
                    if !handle_broken_upstream(
                        &state,
                        &candidates,
                        &mut candidate_index,
                        &mut provider,
                        &mut attempted,
                        &mut pending,
                        &mut request_guard,
                        &mut upstream_sink,
                        &mut upstream_stream,
                        &mut oauth_access_token,
                        &mut client_sink,
                        detail,
                    )
                    .await
                    {
                        break;
                    }
                    last_upstream_activity = tokio::time::Instant::now();
                    continue;
                }
                last_upstream_activity = tokio::time::Instant::now();

                let quota_bytes = match &upstream_message {
                    UpstreamMessage::Text(text) => text.as_bytes(),
                    UpstreamMessage::Binary(bytes) => bytes.as_ref(),
                    _ => &[],
                };
                if let Ok(value) = serde_json::from_slice::<Value>(quota_bytes) {
                    if let Some(observation) =
                        codex_companion_core::quota_observation::QuotaObservation::from_event(
                            &value,
                        )
                    {
                        let _ = codex_companion_core::quota_observation::record_observation(
                            &state.store,
                            &provider,
                            &observation,
                        );
                    }
                }

                if let Some(preload) = pending.preload.as_mut() {
                    let bytes = match &upstream_message {
                        UpstreamMessage::Text(t) => t.as_bytes(),
                        UpstreamMessage::Binary(b) => b.as_ref(),
                        _ => &[],
                    };
                    let progress = preload.accept(bytes);
                    let result = match progress {
                        Ok(crate::websocket_history::Progress::Waiting) => continue,
                        Ok(crate::websocket_history::Progress::Send { frame, final_chunk }) => {
                            if !websocket_provider_available(
                                &state,
                                &provider,
                                pending.request.as_ref(),
                            ) {
                                Err("账号配额或策略已禁止继续预载，未发送生成请求")
                            } else {
                                let result = upstream_sink
                                    .as_mut()
                                    .unwrap()
                                    .send(UpstreamMessage::Text(frame.to_string().into()))
                                    .await
                                    .map_err(|_| "历史预载发送结果未知，未重放请求");
                                if final_chunk && result.is_ok() {
                                    pending.preload = None;
                                }
                                result
                            }
                        }
                        Err(detail) => Err(detail),
                    };
                    if let Err(detail) = result {
                        if let Some(audit) = pending.audit.as_mut() {
                            audit.finish(Some(502), "failed", Some(detail));
                        }
                        let _ = client_sink.send(websocket_failed_event(detail)).await;
                        pending.clear();
                        discard_upstream_connection(&mut upstream_sink, &mut upstream_stream);
                    }
                    continue;
                }

                let upstream_event =
                    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider) {
                        let payload = match &upstream_message {
                            UpstreamMessage::Text(t) => t.as_bytes(),
                            UpstreamMessage::Binary(b) => b.as_ref(),
                            _ => &[],
                        };
                        let value: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
                        if value["type"] == "response.completed" {
                            if let Some(id) = value.pointer("/response/id").and_then(Value::as_str)
                            {
                                connection_responses.insert(id.to_string());
                            }
                        }
                        if matches!(
                            value["type"].as_str(),
                            Some("response.done" | "response.incomplete")
                        ) {
                            let detail = "ChatGPT 套餐响应缺少 response.completed 完成事件";
                            if let Some(audit) = pending.audit.as_mut() {
                                audit.finish(Some(502), "failed", Some(detail));
                            }
                            let _ = client_sink.send(websocket_failed_event(detail)).await;
                            pending.clear();
                            continue;
                        }
                        inspect_upstream_message(&upstream_message)
                    } else {
                        inspect_upstream_message(&upstream_message)
                    };
                let terminal_failure =
                    matches!(&upstream_event, WebSocketUpstreamEvent::Failure { .. });
                match upstream_event {
                    WebSocketUpstreamEvent::Failure { detail, status } => {
                        if is_request_size_failure(status, &detail) {
                            let code = if codex_companion_health::is_context_length_failure(&detail)
                            {
                                "context_length_exceeded"
                            } else {
                                "request_too_large"
                            };
                            let detail = "上游拒绝请求大小或上下文长度，请压缩会话、移除大段日志/图片，或新建会话";
                            if let Some(audit) = pending.audit.as_mut() {
                                audit.finish(Some(413), "rejected", Some(detail));
                            }
                            let _ = client_sink
                                .send(websocket_failed_event_with_code(detail, code))
                                .await;
                            pending.clear();
                            continue;
                        }

                        if pending.can_replay()
                            && !pending.history_recovery_attempted
                            && !codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&provider)
                        {
                            let bytes = match pending.request.as_ref() {
                                Some(ClientMessage::Text(t)) => t.as_bytes(),
                                Some(ClientMessage::Binary(b)) => b.as_ref(),
                                _ => &[],
                            };
                            if let Some(body) =
                                crate::public_responses::recover_history(bytes, &detail)
                            {
                                pending.history_recovery_attempted = true;
                                let frame = ClientMessage::Text(
                                    String::from_utf8_lossy(&body).into_owned().into(),
                                );
                                pending.request = Some(frame.clone());
                                pending.reset_after_replay();
                                if upstream_sink
                                    .as_mut()
                                    .unwrap()
                                    .send(client_to_upstream_for_provider(
                                        frame,
                                        &provider,
                                        session_mapping_enabled(&state),
                                        Some(&state.store),
                                    ))
                                    .await
                                    .is_ok()
                                {
                                    continue;
                                }
                                pending.replay_blocked = true;
                                discard_upstream_connection(
                                    &mut upstream_sink,
                                    &mut upstream_stream,
                                );
                            }
                        }

                        if pending.can_replay()
                            && !matches!(status, Some(401 | 429))
                            && codex_companion_health::is_content_moderation_failure(&detail)
                        {
                            let mut delivered = true;
                            for frame in crate::moderation::frames(session_model.as_deref()) {
                                if client_sink
                                    .send(ClientMessage::Text(frame.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    delivered = false;
                                    break;
                                }
                            }
                            if let Some(audit) = pending.audit.as_mut() {
                                audit.finish(Some(200), "rejected", Some("content_moderation"));
                            }
                            pending.clear();
                            attempted.clear();
                            if !delivered {
                                break;
                            }
                            continue;
                        }
                        let payload = match &upstream_message {
                            UpstreamMessage::Text(text) => text.as_bytes(),
                            UpstreamMessage::Binary(bytes) => bytes.as_ref(),
                            _ => &[],
                        };
                        if let Some(seconds) = std::str::from_utf8(payload)
                            .ok()
                            .and_then(codex_companion_health::failure_retry_after_seconds)
                        {
                            if classify_failure(status, &detail).cooldown {
                                update_health(&state.store, &provider.id, |health| {
                                    codex_companion_health::extend_cooldown(health, seconds)
                                });
                            }
                        }
                        if let Some(audit) = pending.audit.as_mut() {
                            audit.fail(status, &detail);
                        }
                        if pending.can_replay() {
                            let mut recovery_status = status;
                            let mut recovery_failure = None;
                            let mut recovery_detail = detail.clone();
                            let should_refresh_oauth = status
                                == Some(StatusCode::UNAUTHORIZED.as_u16())
                                && provider_uses_codex_oauth(&provider)
                                && oauth_access_token
                                    .as_deref()
                                    .is_some_and(|token| !token.trim().is_empty());
                            if should_refresh_oauth
                                && pending.take_oauth_unauthorized_refresh_attempt()
                            {
                                if let Some(audit) = pending.audit.as_mut() {
                                    audit.attempt(&provider.id, "fallback");
                                }
                                match refresh_and_reconnect_current_oauth_websocket(
                                    &state,
                                    &mut candidate_index,
                                    &mut provider,
                                    &mut request_guard,
                                    &mut upstream_sink,
                                    &mut upstream_stream,
                                    &mut oauth_access_token,
                                    pending.request.as_ref(),
                                )
                                .await
                                {
                                    Ok(()) => {
                                        append_event(
                                            &state.store,
                                            "refresh",
                                            Some(provider.id.clone()),
                                            "WebSocket 上游 in-band 401，OAuth token 刷新后已重连并重放请求"
                                                .to_string(),
                                        );
                                        pending.reset_after_replay();
                                        last_upstream_activity = tokio::time::Instant::now();
                                        continue;
                                    }
                                    Err(error) => {
                                        if let Some(audit) = pending.audit.as_mut() {
                                            audit.fail(error.status, &error.message);
                                        }
                                        recovery_status = error.status.or(status);
                                        recovery_failure = error.failure;
                                        recovery_detail = format!("{detail}; {}", error.message);
                                    }
                                }
                            }
                            if recover_websocket_before_output(
                                &state,
                                &candidates,
                                &mut candidate_index,
                                &mut provider,
                                &mut attempted,
                                &mut pending,
                                &mut request_guard,
                                &mut upstream_sink,
                                &mut upstream_stream,
                                &mut oauth_access_token,
                                recovery_status,
                                recovery_failure,
                                &recovery_detail,
                                false,
                            )
                            .await
                            {
                                last_upstream_activity = tokio::time::Instant::now();
                                continue;
                            }
                            if flush_pending_messages(&mut client_sink, &mut pending)
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if client_sink
                                .send(restore_websocket_tools(
                                    upstream_message,
                                    &pending.tool_identity,
                                ))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            pending.clear();
                            continue;
                        }
                        record_websocket_failure(&state, &provider, status, None, &detail);
                    }
                    WebSocketUpstreamEvent::OutputStarted => {
                        if let Some(audit) = pending.audit.as_ref() {
                            audit.first_response();
                        }
                        pending.mark_output_started();
                    }
                    WebSocketUpstreamEvent::Terminal => {
                        if let Some(request) = pending.request.as_ref().and_then(frame_json) {
                            let bytes = match &upstream_message {
                                UpstreamMessage::Text(t) => t.as_bytes(),
                                UpstreamMessage::Binary(b) => b.as_ref(),
                                _ => &[],
                            };
                            if let Ok(mut event) = serde_json::from_slice(bytes) {
                                pending.tool_identity.restore(&mut event);
                                continuation_history.record(request, &event);
                            }
                        }
                        if let Some(audit) = pending.audit.as_mut() {
                            let bytes = match &upstream_message {
                                UpstreamMessage::Text(text) => text.as_bytes(),
                                UpstreamMessage::Binary(bytes) => bytes.as_ref(),
                                _ => &[],
                            };
                            if let Ok(value) = serde_json::from_slice(bytes) {
                                audit.record_usage(&value);
                            }
                        }
                        if flush_pending_messages(&mut client_sink, &mut pending)
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if client_sink
                            .send(restore_websocket_tools(
                                upstream_message,
                                &pending.tool_identity,
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        record_health_success(&state.store, &provider.id);
                        if let Some(audit) = pending.audit.as_mut() {
                            audit.finish(Some(200), "succeeded", None);
                        }
                        pending.clear();
                        attempted.clear();
                        continue;
                    }
                    WebSocketUpstreamEvent::Other => {}
                }

                if pending.request.is_some() && !pending.visible_output && !terminal_failure {
                    if !pending.buffer(upstream_message) {
                        let detail = "上游 WebSocket 在可见输出前发送了过多元数据";
                        if recover_websocket_before_output(
                            &state,
                            &candidates,
                            &mut candidate_index,
                            &mut provider,
                            &mut attempted,
                            &mut pending,
                            &mut request_guard,
                            &mut upstream_sink,
                            &mut upstream_stream,
                            &mut oauth_access_token,
                            None,
                            None,
                            detail,
                            false,
                        )
                        .await
                        {
                            last_upstream_activity = tokio::time::Instant::now();
                            continue;
                        }
                        if client_sink
                            .send(websocket_failed_event(detail))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        pending.clear();
                    }
                    continue;
                }
                if (pending.visible_output || terminal_failure)
                    && flush_pending_messages(&mut client_sink, &mut pending)
                        .await
                        .is_err()
                {
                    break;
                }
                if client_sink
                    .send(restore_websocket_tools(
                        upstream_message,
                        &pending.tool_identity,
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
                if terminal_failure {
                    pending.clear();
                }
            }
            WebSocketBridgeEvent::Heartbeat => {
                last_transport_activity = last_transport_activity.max(last_upstream_activity);
                let expired = last_transport_activity.elapsed() >= WEBSOCKET_HEARTBEAT_TIMEOUT;
                let sent = if expired {
                    false
                } else if let Some(sink) = upstream_sink.as_mut() {
                    sink.send(UpstreamMessage::Ping(bytes::Bytes::from_static(
                        HEARTBEAT_PAYLOAD,
                    )))
                    .await
                    .is_ok()
                } else {
                    true
                };
                if !sent {
                    if !handle_broken_upstream(
                        &state,
                        &candidates,
                        &mut candidate_index,
                        &mut provider,
                        &mut attempted,
                        &mut pending,
                        &mut request_guard,
                        &mut upstream_sink,
                        &mut upstream_stream,
                        &mut oauth_access_token,
                        &mut client_sink,
                        "上游 WebSocket 心跳失活",
                    )
                    .await
                    {
                        break;
                    }
                    last_upstream_activity = tokio::time::Instant::now();
                    last_transport_activity = last_upstream_activity;
                }
            }
            WebSocketBridgeEvent::IdleTimeout => {
                let detail = if pending.visible_output {
                    "上游 WebSocket 在输出开始后空闲超时"
                } else {
                    "上游 WebSocket 在可见输出前空闲超时"
                };
                if !handle_broken_upstream(
                    &state,
                    &candidates,
                    &mut candidate_index,
                    &mut provider,
                    &mut attempted,
                    &mut pending,
                    &mut request_guard,
                    &mut upstream_sink,
                    &mut upstream_stream,
                    &mut oauth_access_token,
                    &mut client_sink,
                    detail,
                )
                .await
                {
                    break;
                }
                last_upstream_activity = tokio::time::Instant::now();
            }
        }
    }
    let _ = client_sink.send(ClientMessage::Close(None)).await;
    if let Some(mut upstream_sink) = upstream_sink {
        let _ = upstream_sink.send(UpstreamMessage::Close(None)).await;
    }
}

#[derive(Default)]
struct PendingWebSocketResponse {
    audit: Option<WebSocketRequestAudit>,
    tool_identity: crate::tool_identity::ToolIdentity,
    request: Option<ClientMessage>,
    started_at: Option<tokio::time::Instant>,
    visible_output: bool,
    oauth_unauthorized_refresh_attempted: bool,
    history_recovery_attempted: bool,
    replay_blocked: bool,
    preload: Option<crate::websocket_history::HistoryPreload>,
    prefetched: VecDeque<UpstreamMessage>,
    prefetched_bytes: usize,
}

impl PendingWebSocketResponse {
    fn begin(&mut self, request: ClientMessage) {
        let payload: &[u8] = match &request {
            ClientMessage::Text(t) => t.as_bytes(),
            ClientMessage::Binary(b) => b.as_ref(),
            _ => &[],
        };
        self.tool_identity = crate::tool_identity::ToolIdentity::from_request(payload);
        self.request = Some(request);
        self.started_at = Some(tokio::time::Instant::now());
        self.visible_output = false;
        self.oauth_unauthorized_refresh_attempted = false;
        self.history_recovery_attempted = false;
        self.replay_blocked = false;
        self.preload = None;
        self.prefetched.clear();
        self.prefetched_bytes = 0;
    }

    fn can_replay(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| frame_previous_response(request).is_none())
            && !self.visible_output
            && !self.replay_blocked
    }

    fn mark_replayed(&mut self) {
        self.started_at = Some(tokio::time::Instant::now());
        self.visible_output = false;
        self.prefetched.clear();
        self.prefetched_bytes = 0;
    }

    fn reset_after_replay(&mut self) {
        self.mark_replayed();
    }

    fn mark_output_started(&mut self) {
        self.visible_output = true;
    }

    /// A single Responses request may only force-refresh OAuth once after an
    /// in-band 401. Retrying the request with the refreshed token is safe
    /// before output begins; doing it repeatedly can otherwise loop forever
    /// when the account itself has been revoked.
    fn take_oauth_unauthorized_refresh_attempt(&mut self) -> bool {
        if self.oauth_unauthorized_refresh_attempted {
            return false;
        }
        self.oauth_unauthorized_refresh_attempted = true;
        true
    }

    fn buffer(&mut self, message: UpstreamMessage) -> bool {
        let message_bytes = websocket_message_size(&message);
        if self.prefetched.len() >= MAX_WEBSOCKET_PREFLIGHT_MESSAGES
            || self.prefetched_bytes.saturating_add(message_bytes) > MAX_WEBSOCKET_PREFLIGHT_BYTES
        {
            return false;
        }
        self.prefetched_bytes = self.prefetched_bytes.saturating_add(message_bytes);
        self.prefetched.push_back(message);
        true
    }

    fn clear(&mut self) {
        self.audit.take();
        self.request = None;
        self.started_at = None;
        self.visible_output = false;
        self.oauth_unauthorized_refresh_attempted = false;
        self.history_recovery_attempted = false;
        self.replay_blocked = false;
        self.preload = None;
        self.prefetched.clear();
        self.prefetched_bytes = 0;
    }
}

#[derive(Debug)]
enum WebSocketUpstreamEvent {
    Other,
    OutputStarted,
    Terminal,
    Failure { detail: String, status: Option<u16> },
}

#[allow(clippy::too_many_arguments)]
async fn recover_websocket_before_output(
    state: &RelayState,
    candidates: &[ProviderConfig],
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    attempted: &mut HashSet<usize>,
    pending: &mut PendingWebSocketResponse,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    status: Option<u16>,
    failure: Option<FailureClassification>,
    detail: &str,
    allow_current_provider_reconnect: bool,
) -> bool {
    record_websocket_failure(state, provider, status, failure, detail);
    if let Some(audit) = pending.audit.as_mut() {
        audit.fail(status, detail);
    }
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
        || !pending.can_replay()
        || codex_companion_health::is_content_moderation_failure(detail)
    {
        return false;
    }
    let replay = pending.request.as_ref();
    match connect_next_websocket(
        state,
        candidates,
        *candidate_index,
        attempted,
        replay,
        &mut pending.audit,
    )
    .await
    {
        Ok((next_index, next_provider, next_upstream)) => {
            append_event(
                &state.store,
                "fallback",
                Some(provider.id.clone()),
                format!(
                    "WebSocket 上游失败，切换到 Provider {}: {detail}",
                    next_provider.id
                ),
            );
            install_websocket_connection(
                state,
                candidate_index,
                provider,
                request_guard,
                upstream_sink,
                upstream_stream,
                oauth_access_token,
                next_index,
                next_provider,
                next_upstream,
            );
            pending.reset_after_replay();
            true
        }
        Err(error) => {
            if allow_current_provider_reconnect
                && reconnect_current_websocket(
                    state,
                    candidate_index,
                    provider,
                    request_guard,
                    upstream_sink,
                    upstream_stream,
                    oauth_access_token,
                    replay,
                    &mut pending.audit,
                )
                .await
            {
                append_event(
                    &state.store,
                    "fallback",
                    Some(provider.id.clone()),
                    format!(
                        "WebSocket 上游连接中断，重新连接 Provider {}: {detail}",
                        provider.id
                    ),
                );
                pending.reset_after_replay();
                return true;
            }
            append_event(
                &state.store,
                "error",
                Some(provider.id.clone()),
                format!("WebSocket fallback 失败: {error}"),
            );
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn reconnect_current_websocket(
    state: &RelayState,
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    replay: Option<&ClientMessage>,
    audit: &mut Option<WebSocketRequestAudit>,
) -> bool {
    if !websocket_provider_available(state, provider, replay) {
        return false;
    }
    if let Some(audit) = audit.as_mut() {
        audit.attempt(&provider.id, "fallback");
    }
    let current_provider = provider.clone();
    let mut upstream = match connect_provider_websocket_with_options(
        state,
        &current_provider,
        true,
        request_guard.account_permit.clone(),
    )
    .await
    {
        Ok(upstream) => upstream,
        Err(error) => {
            record_websocket_failure(
                state,
                &current_provider,
                error.status,
                error.failure,
                &error.message,
            );
            if let Some(audit) = audit.as_mut() {
                audit.fail(error.status, &error.message);
            }
            return false;
        }
    };
    if let Some(frame) = replay {
        if let Err(error) = upstream
            .websocket
            .send(client_to_upstream_for_provider(
                frame.clone(),
                &current_provider,
                session_mapping_enabled(state),
                Some(&state.store),
            ))
            .await
        {
            let detail = format!("WebSocket 重放请求失败: {error}");
            record_websocket_failure(state, &current_provider, None, None, &detail);
            if let Some(audit) = audit.as_mut() {
                audit.fail(None, &detail);
            }
            return false;
        }
    }
    let current_index = *candidate_index;
    install_websocket_connection(
        state,
        candidate_index,
        provider,
        request_guard,
        upstream_sink,
        upstream_stream,
        oauth_access_token,
        current_index,
        current_provider,
        upstream,
    );
    true
}

#[allow(clippy::too_many_arguments)]
async fn refresh_and_reconnect_current_oauth_websocket(
    state: &RelayState,
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    replay: Option<&ClientMessage>,
) -> Result<(), WebSocketConnectError> {
    let failed_access_token = oauth_access_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            WebSocketConnectError::message("当前 WebSocket 未记录 OAuth access token")
        })?;
    let provider_client = state
        .provider_client(provider)
        .map_err(WebSocketConnectError::message)?;
    refresh_codex_auth_snapshot_after_unauthorized_detailed_with_client(
        provider,
        failed_access_token,
        &provider_client,
    )
    .await
    .map_err(WebSocketConnectError::oauth)
    .map_err(|error| error.with_prefix("WebSocket in-band OAuth 401 后刷新失败"))?;

    // The refresh helper has already persisted the new snapshot. Do not issue
    // a second forced refresh if its replacement handshake also returns 401;
    // this request has a one-shot recovery budget.
    let current_provider = provider.clone();
    let mut upstream = connect_provider_websocket_with_options(
        state,
        &current_provider,
        false,
        request_guard.account_permit.clone(),
    )
    .await?;
    if let Some(frame) = replay {
        upstream
            .websocket
            .send(client_to_upstream_for_provider(
                frame.clone(),
                &current_provider,
                session_mapping_enabled(state),
                Some(&state.store),
            ))
            .await
            .map_err(|error| {
                WebSocketConnectError::message(format!(
                    "WebSocket OAuth 刷新后重放请求失败: {error}"
                ))
            })?;
    }
    let current_index = *candidate_index;
    install_websocket_connection(
        state,
        candidate_index,
        provider,
        request_guard,
        upstream_sink,
        upstream_stream,
        oauth_access_token,
        current_index,
        current_provider,
        upstream,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn reconnect_websocket_from_start(
    state: &RelayState,
    candidates: &[ProviderConfig],
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    attempted: &mut HashSet<usize>,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    replay: Option<&ClientMessage>,
    audit: &mut Option<WebSocketRequestAudit>,
    send_replay: bool,
) -> Result<(), String> {
    request_guard.account_permit.take();
    let (next_index, next_provider, next_upstream) =
        connect_candidate_websocket_from(state, candidates, 0, replay, audit, None, send_replay)
            .await?;
    install_websocket_connection(
        state,
        candidate_index,
        provider,
        request_guard,
        upstream_sink,
        upstream_stream,
        oauth_access_token,
        next_index,
        next_provider,
        next_upstream,
    );
    attempted.clear();
    attempted.insert(next_index);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn install_websocket_connection(
    state: &RelayState,
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    next_index: usize,
    next_provider: ProviderConfig,
    next_upstream: ConnectedWebSocket,
) {
    discard_upstream_connection(upstream_sink, upstream_stream);
    *candidate_index = next_index;
    *provider = next_provider;
    *request_guard = state.begin_provider_request(&provider.id);
    let ConnectedWebSocket {
        websocket: next_upstream,
        oauth_access_token: next_oauth_access_token,
        permit,
    } = next_upstream;
    request_guard.account_permit = Some(permit);
    *oauth_access_token = next_oauth_access_token;
    let (next_sink, next_stream) = next_upstream.split();
    *upstream_sink = Some(next_sink);
    *upstream_stream = Some(next_stream);
}

fn discard_upstream_connection(
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
) {
    let _ = upstream_sink.take();
    let _ = upstream_stream.take();
}

#[allow(clippy::too_many_arguments)]
async fn handle_broken_upstream(
    state: &RelayState,
    candidates: &[ProviderConfig],
    candidate_index: &mut usize,
    provider: &mut ProviderConfig,
    attempted: &mut HashSet<usize>,
    pending: &mut PendingWebSocketResponse,
    request_guard: &mut crate::state::ProviderRequestGuard,
    upstream_sink: &mut Option<UpstreamSink>,
    upstream_stream: &mut Option<UpstreamStream>,
    oauth_access_token: &mut Option<String>,
    client_sink: &mut ClientSink,
    detail: &str,
) -> bool {
    if let Some(audit) = pending.audit.as_mut() {
        audit.fail(None, detail);
    }
    discard_upstream_connection(upstream_sink, upstream_stream);
    let attempted_replay = pending.can_replay();
    if attempted_replay
        && recover_websocket_before_output(
            state,
            candidates,
            candidate_index,
            provider,
            attempted,
            pending,
            request_guard,
            upstream_sink,
            upstream_stream,
            oauth_access_token,
            None,
            None,
            detail,
            true,
        )
        .await
    {
        return true;
    }
    if pending.request.is_none() {
        return true;
    }
    if !attempted_replay {
        record_websocket_failure(state, provider, None, None, detail);
    }
    if flush_pending_messages(client_sink, pending).await.is_err() {
        return false;
    }
    if client_sink
        .send(websocket_failed_event(detail))
        .await
        .is_err()
    {
        return false;
    }
    pending.clear();
    true
}

async fn flush_pending_messages(
    client_sink: &mut ClientSink,
    pending: &mut PendingWebSocketResponse,
) -> Result<(), ()> {
    while let Some(message) = pending.prefetched.pop_front() {
        client_sink
            .send(restore_websocket_tools(message, &pending.tool_identity))
            .await
            .map_err(|_| ())?;
    }
    pending.prefetched_bytes = 0;
    Ok(())
}

fn record_websocket_failure(
    state: &RelayState,
    provider: &ProviderConfig,
    status: Option<u16>,
    failure: Option<FailureClassification>,
    detail: &str,
) {
    // Local admission failures are not upstream credential failures.
    if detail.starts_with("account_concurrency_") || detail == "account_policy_unavailable" {
        return;
    }
    let failure = failure.unwrap_or_else(|| classify_failure(status, detail));
    if !matches!(
        failure.kind,
        codex_companion_core::HealthFailureKind::RequestRejected
    ) {
        update_health(&state.store, &provider.id, |health| {
            mark_failure(health, &failure, detail.to_string())
        });
    }
    append_event(
        &state.store,
        "error",
        Some(provider.id.clone()),
        format!("WebSocket Provider {}: {detail}", provider.name),
    );
}

fn inspect_upstream_message(message: &UpstreamMessage) -> WebSocketUpstreamEvent {
    let payload = match message {
        UpstreamMessage::Text(text) => text.as_bytes(),
        UpstreamMessage::Binary(bytes) => bytes.as_ref(),
        _ => return WebSocketUpstreamEvent::Other,
    };
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return WebSocketUpstreamEvent::Other;
    };
    if let Some(detail) = semantic_failure_message(&value) {
        return WebSocketUpstreamEvent::Failure {
            detail,
            status: websocket_event_status(&value),
        };
    }
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if matches!(event_type, "response.completed" | "response.incomplete")
        || value
            .pointer("/choices/0/finish_reason")
            .is_some_and(|reason| !reason.is_null())
    {
        return WebSocketUpstreamEvent::Terminal;
    }
    if response_event_has_visible_output(&value) {
        return WebSocketUpstreamEvent::OutputStarted;
    }
    WebSocketUpstreamEvent::Other
}

fn websocket_event_status(value: &Value) -> Option<u16> {
    [
        value.pointer("/response/error/status"),
        value.pointer("/error/status"),
        value.get("status_code"),
        value.get("status"),
    ]
    .into_iter()
    .flatten()
    .find_map(|status| {
        status
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
            .or_else(|| status.as_str().and_then(|status| status.parse().ok()))
    })
}

fn websocket_message_size(message: &UpstreamMessage) -> usize {
    match message {
        UpstreamMessage::Text(text) => text.len(),
        UpstreamMessage::Binary(bytes)
        | UpstreamMessage::Ping(bytes)
        | UpstreamMessage::Pong(bytes) => bytes.len(),
        UpstreamMessage::Close(_) | UpstreamMessage::Frame(_) => 0,
    }
}

fn websocket_failed_event(detail: &str) -> ClientMessage {
    websocket_failed_event_with_code(detail, "upstream_websocket_failed")
}

fn websocket_failed_event_with_code(detail: &str, code: &str) -> ClientMessage {
    let event = json!({
        "type": "response.failed",
        "response": {
            "id": "resp_codex_companion",
            "object": "response",
            "status": "failed",
            "output": [],
            "error": {
                "code": code,
                "message": detail,
            }
        }
    });
    ClientMessage::Text(event.to_string().into())
}

fn websocket_transport_error_event(detail: &str) -> ClientMessage {
    let event = json!({
        "type": "error",
        "error": {
            "code": "upstream_websocket_unavailable",
            "message": detail,
        }
    });
    ClientMessage::Text(event.to_string().into())
}

/// 白名单非空时，检查客户端帧里请求的模型是否越权；返回越权的模型名。
fn frame_disallowed_model(message: &ClientMessage, allowed_models: &[String]) -> Option<String> {
    if allowed_models.is_empty() {
        return None;
    }
    let payload: &[u8] = match message {
        ClientMessage::Text(text) => text.as_bytes(),
        ClientMessage::Binary(bytes) => bytes,
        _ => return None,
    };
    let value = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
    // 校验帧内所有可能生效的 model 字段，任一越权即拒绝；只取第一个存在的
    // 字段会被 {"model":合法,"response":{"model":越权}} 这类嵌套载荷绕过。
    let candidates = [
        value.get("model"),
        value
            .get("response")
            .and_then(|response| response.get("model")),
        value
            .get("session")
            .and_then(|session| session.get("model")),
    ];
    for candidate in candidates.into_iter().flatten() {
        let Some(model) = candidate
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
        else {
            continue;
        };
        if !allowed_models.iter().any(|allowed| allowed == model) {
            return Some(model.to_string());
        }
    }
    None
}

#[cfg(test)]
fn client_to_upstream(message: ClientMessage, provider_kind: &ProviderKind) -> UpstreamMessage {
    let message = if *provider_kind == ProviderKind::OfficialCodex {
        normalize_official_client_frame(message)
    } else {
        message
    };
    match message {
        ClientMessage::Text(text) => UpstreamMessage::Text(text.to_string().into()),
        ClientMessage::Binary(bytes) => UpstreamMessage::Binary(bytes),
        ClientMessage::Ping(bytes) => UpstreamMessage::Ping(bytes),
        ClientMessage::Pong(bytes) => UpstreamMessage::Pong(bytes),
        ClientMessage::Close(_) => UpstreamMessage::Close(None),
    }
}

fn client_to_upstream_for_provider(
    message: ClientMessage,
    provider: &ProviderConfig,
    map_session_ids: bool,
    store: Option<&codex_companion_core::ConfigStore>,
) -> UpstreamMessage {
    client_message_to_upstream(normalize_client_frame_for_provider(
        message,
        provider,
        map_session_ids,
        store,
    ))
}

fn client_message_to_upstream(message: ClientMessage) -> UpstreamMessage {
    match message {
        ClientMessage::Text(text) => UpstreamMessage::Text(text.to_string().into()),
        ClientMessage::Binary(bytes) => UpstreamMessage::Binary(bytes),
        ClientMessage::Ping(bytes) => UpstreamMessage::Ping(bytes),
        ClientMessage::Pong(bytes) => UpstreamMessage::Pong(bytes),
        ClientMessage::Close(_) => UpstreamMessage::Close(None),
    }
}

fn frame_json(message: &ClientMessage) -> Option<Value> {
    let bytes = match message {
        ClientMessage::Text(t) => t.as_bytes(),
        ClientMessage::Binary(b) => b.as_ref(),
        _ => return None,
    };
    serde_json::from_slice(bytes).ok()
}

fn frame_previous_response(message: &ClientMessage) -> Option<String> {
    let payload: &[u8] = match message {
        ClientMessage::Text(t) => t.as_bytes(),
        ClientMessage::Binary(b) => b.as_ref(),
        _ => return None,
    };
    let value: Value = serde_json::from_slice(payload).ok()?;
    value
        .get("response")
        .unwrap_or(&value)
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn inherit_session_tools(
    message: ClientMessage,
    session_tools: &mut Option<Value>,
    lite: bool,
) -> ClientMessage {
    let payload: &[u8] = match &message {
        ClientMessage::Text(t) => t.as_bytes(),
        ClientMessage::Binary(b) => b.as_ref(),
        _ => return message,
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(payload) else {
        return message;
    };
    match value["type"].as_str() {
        Some("session.update") => {
            let session = value.get("session").unwrap_or(&value);
            if let Some(tools) = session.get("tools") {
                *session_tools = Some(tools.clone());
            }
        }
        Some("response.create") => {
            let request = if value["response"].is_object() {
                &mut value["response"]
            } else {
                &mut value
            };
            if let Some(object) = request.as_object_mut() {
                if let Some(tools) = session_tools.as_ref() {
                    object.entry("tools").or_insert_with(|| tools.clone());
                }
                if lite {
                    let metadata = object.entry("client_metadata").or_insert_with(|| json!({}));
                    if !metadata.is_object() {
                        *metadata = json!({});
                    }
                    metadata["ws_request_header_x_openai_internal_codex_responses_lite"] =
                        json!(true);
                }
            }
        }
        _ => return message,
    }
    match message {
        ClientMessage::Binary(_) => ClientMessage::Binary(value.to_string().into_bytes().into()),
        _ => ClientMessage::Text(value.to_string().into()),
    }
}

fn normalize_client_frame_for_provider(
    message: ClientMessage,
    provider: &ProviderConfig,
    map_session_ids: bool,
    store: Option<&codex_companion_core::ConfigStore>,
) -> ClientMessage {
    match message {
        ClientMessage::Text(text) => {
            let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
                return ClientMessage::Text(text);
            };
            if let Some(store) = store {
                let request = if value["response"].is_object() {
                    &mut value["response"]
                } else {
                    &mut value
                };
                if let Err(error) = crate::model_preferences::apply(
                    store,
                    provider,
                    &mut HeaderMap::new(),
                    request,
                    true,
                ) {
                    let _ = codex_companion_core::append_diagnostic_log(
                        &store.data_dir(),
                        "warn",
                        "model-settings",
                        &error,
                    );
                }
            }
            crate::session_identity::body(provider, &mut value, map_session_ids);
            if !normalize_client_json_for_provider(&mut value, provider) && !map_session_ids {
                return ClientMessage::Text(text);
            }
            ClientMessage::Text(value.to_string().into())
        }
        ClientMessage::Binary(bytes) => {
            let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
                return ClientMessage::Binary(bytes);
            };
            if let Some(store) = store {
                let request = if value["response"].is_object() {
                    &mut value["response"]
                } else {
                    &mut value
                };
                if let Err(error) = crate::model_preferences::apply(
                    store,
                    provider,
                    &mut HeaderMap::new(),
                    request,
                    true,
                ) {
                    let _ = codex_companion_core::append_diagnostic_log(
                        &store.data_dir(),
                        "warn",
                        "model-settings",
                        &error,
                    );
                }
            }
            crate::session_identity::body(provider, &mut value, map_session_ids);
            if !normalize_client_json_for_provider(&mut value, provider) && !map_session_ids {
                return ClientMessage::Binary(bytes);
            }
            serde_json::to_vec(&value)
                .map(|value| ClientMessage::Binary(value.into()))
                .unwrap_or(ClientMessage::Binary(bytes))
        }
        message => message,
    }
}

fn normalize_client_json_for_provider(value: &mut Value, provider: &ProviderConfig) -> bool {
    let mut changed = false;
    if value["type"] == "response.create" {
        if provider.kind != ProviderKind::OfficialCodex {
            crate::public_responses::normalize(value);
        }
        let mut headers = HeaderMap::new();
        crate::responses_lite::normalize(
            &mut headers,
            value,
            provider.kind == ProviderKind::OfficialCodex,
            false,
        );
        if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
            let request = if value["response"].is_object() {
                &mut value["response"]
            } else {
                &mut *value
            };
            // Admission already validated the unchanged request.
            if crate::plan_request::normalize(request, true).is_err() {
                return false;
            }
        }
        changed = true;
    }
    if provider.kind == ProviderKind::OfficialCodex {
        changed |= normalize_official_input_item_ids(value);
    }
    for pointer in ["/model", "/response/model", "/session/model"] {
        changed |= rewrite_websocket_model(value, pointer, provider);
    }
    changed
}

fn rewrite_websocket_model(value: &mut Value, pointer: &str, provider: &ProviderConfig) -> bool {
    let Some(model) = value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return false;
    };
    let Some(mapped) = provider.model_map.get(model) else {
        return false;
    };
    if mapped == model {
        return false;
    }
    if let Some(target) = value.pointer_mut(pointer) {
        *target = Value::String(mapped.clone());
        return true;
    }
    false
}

fn frame_has_type(message: &ClientMessage, expected: &str) -> bool {
    let payload: &[u8] = match message {
        ClientMessage::Text(text) => text.as_bytes(),
        ClientMessage::Binary(bytes) => bytes,
        _ => return false,
    };
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|event_type| event_type == expected)
}

fn websocket_provider_available(
    state: &RelayState,
    provider: &ProviderConfig,
    frame: Option<&ClientMessage>,
) -> bool {
    let value = frame.and_then(|frame| {
        let bytes: &[u8] = match frame {
            ClientMessage::Text(text) => text.as_bytes(),
            ClientMessage::Binary(bytes) => bytes,
            _ => return None,
        };
        serde_json::from_slice::<Value>(bytes).ok()
    });
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
        && value.as_ref().is_some_and(|value| {
            let request = value
                .get("response")
                .or_else(|| value.get("session"))
                .unwrap_or(value);
            crate::plan_request::validate(request, true).is_err()
        })
    {
        return false;
    }
    let models = value
        .as_ref()
        .map(|value| {
            [
                value.get("model"),
                value.pointer("/response/model"),
                value.pointer("/session/model"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if models.is_empty() && frame.is_some_and(|frame| frame_has_type(frame, "response.create")) {
        let Ok(config) = state.store.load() else {
            return false;
        };
        let policy = &config.relay.account_protection;
        if !policy.excluded_models.is_empty()
            || policy
                .providers
                .get(&provider.id)
                .is_some_and(|p| !p.excluded_models.is_empty())
        {
            return false;
        }
    }
    crate::proxy::provider_available(state, provider, None)
        && models
            .into_iter()
            .all(|model| crate::proxy::provider_available(state, provider, Some(model)))
}

fn frame_model(message: &ClientMessage) -> Option<String> {
    let bytes: &[u8] = match message {
        ClientMessage::Text(s) => s.as_bytes(),
        ClientMessage::Binary(b) => b,
        _ => return None,
    };
    let value: Value = serde_json::from_slice(bytes).ok()?;
    value
        .pointer("/response/model")
        .or_else(|| value.get("model"))
        .or_else(|| value.pointer("/session/model"))
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .map(str::to_owned)
}

fn inherit_session_model(message: ClientMessage, model: Option<&str>) -> ClientMessage {
    if !frame_has_type(&message, "response.create") || frame_model(&message).is_some() {
        return message;
    }
    let Some(model) = model else {
        return message;
    };
    let bytes: &[u8] = match &message {
        ClientMessage::Text(s) => s.as_bytes(),
        ClientMessage::Binary(b) => b,
        _ => return message,
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(bytes) else {
        return message;
    };
    if value.get("response").is_some_and(Value::is_object) {
        value["response"]["model"] = json!(model);
    } else {
        value["model"] = json!(model);
    }
    match message {
        ClientMessage::Binary(_) => ClientMessage::Binary(value.to_string().into_bytes().into()),
        _ => ClientMessage::Text(value.to_string().into()),
    }
}

#[cfg(test)]
fn normalize_official_client_frame(message: ClientMessage) -> ClientMessage {
    match message {
        ClientMessage::Text(text) => {
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return ClientMessage::Text(text);
            };
            if !normalize_official_input_item_ids(&mut value) {
                return ClientMessage::Text(text);
            }
            ClientMessage::Text(value.to_string().into())
        }
        ClientMessage::Binary(bytes) => {
            let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return ClientMessage::Binary(bytes);
            };
            if !normalize_official_input_item_ids(&mut value) {
                return ClientMessage::Binary(bytes);
            }
            serde_json::to_vec(&value)
                .map(|value| ClientMessage::Binary(value.into()))
                .unwrap_or(ClientMessage::Binary(bytes))
        }
        message => message,
    }
}

fn restore_websocket_tools(
    message: UpstreamMessage,
    identity: &crate::tool_identity::ToolIdentity,
) -> ClientMessage {
    match message {
        UpstreamMessage::Text(text) => {
            let bytes = identity.restore_json(bytes::Bytes::copy_from_slice(text.as_bytes()));
            ClientMessage::Text(String::from_utf8_lossy(&bytes).into_owned().into())
        }
        UpstreamMessage::Binary(bytes) => ClientMessage::Binary(identity.restore_json(bytes)),
        message => upstream_to_client(message),
    }
}

fn upstream_to_client(message: UpstreamMessage) -> ClientMessage {
    match message {
        UpstreamMessage::Text(text) => ClientMessage::Text(text.to_string().into()),
        UpstreamMessage::Binary(bytes) => ClientMessage::Binary(bytes),
        UpstreamMessage::Ping(bytes) => ClientMessage::Ping(bytes),
        UpstreamMessage::Pong(bytes) => ClientMessage::Pong(bytes),
        UpstreamMessage::Close(_) => ClientMessage::Close(None),
        UpstreamMessage::Frame(_) => ClientMessage::Close(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, response::IntoResponse, routing::get, Router};
    use chrono::Utc;
    use codex_companion_core::{
        default_refresh_interval_seconds, ApiClientCreate, ConfigStore, HealthFailureKind,
        ProviderAccountInfo, ProviderGroup, RelayConfig,
    };
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
    };
    use tokio_tungstenite::accept_async;

    type OAuthHeaderPair = (Option<String>, Option<String>);
    type OAuthObservedHeaders = Vec<OAuthHeaderPair>;

    #[derive(Clone)]
    struct OAuthWebSocketRetryState {
        auth_path: PathBuf,
        attempts: Arc<AtomicUsize>,
        observed_headers: Arc<Mutex<OAuthObservedHeaders>>,
    }

    async fn oauth_websocket_retry_handler(
        State(state): State<OAuthWebSocketRetryState>,
        headers: HeaderMap,
        websocket: WebSocketUpgrade,
    ) -> Response {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let account_id = headers
            .get("ChatGPT-Account-Id")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        state
            .observed_headers
            .lock()
            .expect("observed headers")
            .push((authorization, account_id));

        if state.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            std::fs::write(
                &state.auth_path,
                serde_json::json!({
                    "tokens": {
                        "access_token": "new-access",
                        "refresh_token": "refresh-token",
                        "chatgpt_account_id": "workspace-after-refresh",
                        "last_refresh": Utc::now().to_rfc3339(),
                    }
                })
                .to_string(),
            )
            .expect("rotate auth file");
            return (StatusCode::UNAUTHORIZED, "expired access token").into_response();
        }

        websocket
            .on_upgrade(|mut websocket| async move {
                let _ = websocket.close().await;
            })
            .into_response()
    }

    #[derive(Clone)]
    struct InBandOAuthWebSocketRetryState {
        auth_path: PathBuf,
        connections: Arc<AtomicUsize>,
        observed_headers: Arc<Mutex<OAuthObservedHeaders>>,
    }

    async fn in_band_oauth_websocket_retry_handler(
        State(state): State<InBandOAuthWebSocketRetryState>,
        headers: HeaderMap,
        websocket: WebSocketUpgrade,
    ) -> Response {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let account_id = headers
            .get("ChatGPT-Account-Id")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        state
            .observed_headers
            .lock()
            .expect("observed headers")
            .push((authorization, account_id));

        if state.connections.fetch_add(1, Ordering::SeqCst) == 0 {
            let auth_path = state.auth_path.clone();
            return websocket
                .on_upgrade(move |mut websocket| async move {
                    let Some(Ok(ClientMessage::Text(frame))) = websocket.next().await else {
                        return;
                    };
                    assert!(frame.contains("response.create"));
                    std::fs::write(
                        auth_path,
                        serde_json::json!({
                            "tokens": {
                                "access_token": "new-access",
                                "refresh_token": "refresh-token",
                                "chatgpt_account_id": "workspace-after-refresh",
                                "last_refresh": Utc::now().to_rfc3339(),
                            }
                        })
                        .to_string(),
                    )
                    .expect("rotate auth file");
                    websocket
                        .send(ClientMessage::Text(
                            r#"{"type":"response.failed","response":{"status":"failed","error":{"status":401,"message":"expired access token"}}}"#.into(),
                        ))
                        .await
                        .expect("send in-band 401");
                    let _ = websocket.close().await;
                })
                .into_response();
        }

        websocket
            .on_upgrade(|mut websocket| async move {
                let Some(Ok(ClientMessage::Text(frame))) = websocket.next().await else {
                    return;
                };
                assert!(frame.contains("response.create"));
                websocket
                    .send(ClientMessage::Text(
                        r#"{"type":"response.output_text.delta","delta":"after OAuth refresh"}"#
                            .into(),
                    ))
                    .await
                    .expect("send output");
                websocket
                    .send(ClientMessage::Text(
                        r#"{"type":"response.completed","response":{"status":"completed"}}"#.into(),
                    ))
                    .await
                    .expect("send completed");
            })
            .into_response()
    }

    fn provider(id: &str, websocket_url: Option<String>) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            name: id.to_string(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("https://{id}.example.com/v1"),
            websocket_url,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        }
    }

    fn state_with_group(providers: Vec<ProviderConfig>) -> RelayState {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.keep().join("config.json"));
        let provider_order = providers
            .iter()
            .map(|provider| provider.id.clone())
            .collect::<Vec<_>>();
        store
            .update(|config| {
                config.providers = providers
                    .into_iter()
                    .map(|provider| (provider.id.clone(), provider))
                    .collect();
                config.relay = RelayConfig {
                    active_group_id: "test".to_string(),
                    ..RelayConfig::default()
                };
                config.groups.insert(
                    "test".to_string(),
                    ProviderGroup {
                        id: "test".to_string(),
                        name: "Test".to_string(),
                        policy: codex_companion_core::GroupPolicy::PriorityFallback,
                        provider_order,
                        provider_weights: BTreeMap::new(),
                        fallback_enabled: true,
                        priority_failback_interval_seconds: 0,
                        priority_failback_revision: 0,
                        priority_failback_target_provider_id: None,
                    },
                );
                Ok(())
            })
            .expect("config");
        RelayState::new(store, reqwest::Client::new())
    }

    #[tokio::test]
    async fn mixed_group_declines_upgrade_before_connecting_official_provider() {
        let mut official = provider("official", None);
        official.kind = ProviderKind::OfficialCodex;
        // An unreachable upstream proves negotiation happens before dialing it.
        official.base_url = "http://127.0.0.1:1/v1".into();
        let state = state_with_group(vec![official, provider("http-only", None)]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        for official_present in [true, false] {
            if !official_present {
                state
                    .store
                    .update(|config| {
                        config.groups.get_mut("test").unwrap().provider_order =
                            vec!["http-only".into()];
                        Ok(())
                    })
                    .unwrap();
            }
            let error = connect_async(format!("ws://{addr}/v1/responses"))
                .await
                .unwrap_err();
            assert!(
                matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
                if response.status() == StatusCode::UPGRADE_REQUIRED)
            );
        }
        // Authentication still precedes capability negotiation.
        state
            .store
            .update(|config| {
                config.relay.require_api_key = true;
                Ok(())
            })
            .unwrap();
        let error = connect_async(format!("ws://{addr}/v1/responses"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, tokio_tungstenite::tungstenite::Error::Http(response)
            if response.status() == StatusCode::UNAUTHORIZED)
        );
        server.abort();
    }

    #[test]
    fn websocket_transport_requires_every_selected_provider_to_support_it() {
        let mut official = provider("official", None);
        official.kind = ProviderKind::OfficialCodex;
        let state = state_with_group(vec![official, provider("http", None)]);
        assert!(websocket_group_requires_http(&state).unwrap());
        state
            .store
            .update(|config| {
                config.providers.get_mut("http").unwrap().enabled = false;
                Ok(())
            })
            .unwrap();
        assert!(!websocket_group_requires_http(&state).unwrap());
        state
            .store
            .update(|config| {
                config.providers.get_mut("http").unwrap().enabled = true;
                config.groups.get_mut("test").unwrap().policy =
                    codex_companion_core::GroupPolicy::Manual;
                Ok(())
            })
            .unwrap();
        assert!(!websocket_group_requires_http(&state).unwrap());
    }

    #[tokio::test]
    async fn websocket_uses_http_proxy_and_validates_upgrade() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for valid_accept in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let proxy = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"\r\n\r\n") {
                    bytes.push(socket.read_u8().await.unwrap());
                    assert!(bytes.len() < 16384);
                }
                let request = String::from_utf8(bytes).unwrap();
                assert!(request
                    .starts_with("GET http://unreachable.example.test/v1/responses HTTP/1.1"));
                let key = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| value.trim())
                    })
                    .unwrap();
                let accept = if valid_accept {
                    tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes())
                } else {
                    "invalid".to_string()
                };
                socket.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await.unwrap();
                if valid_accept {
                    let mut ws = WebSocketStream::from_raw_socket(
                        socket,
                        tokio_tungstenite::tungstenite::protocol::Role::Server,
                        None,
                    )
                    .await;
                    assert_eq!(
                        ws.next().await.unwrap().unwrap().into_text().unwrap(),
                        "probe"
                    );
                    ws.send(UpstreamMessage::Text("ok".into())).await.unwrap();
                }
            });
            let client = reqwest::Client::builder()
                .http1_only()
                .proxy(reqwest::Proxy::all(format!("http://{address}")).unwrap())
                .build()
                .unwrap();
            let request = "ws://unreachable.example.test/v1/responses"
                .into_client_request()
                .unwrap();
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                connect_websocket_with_client(request, &client),
            )
            .await
            .unwrap();
            if valid_accept {
                let mut websocket = result.unwrap();
                websocket
                    .send(UpstreamMessage::Text("probe".into()))
                    .await
                    .unwrap();
                assert_eq!(
                    websocket
                        .next()
                        .await
                        .unwrap()
                        .unwrap()
                        .into_text()
                        .unwrap(),
                    "ok"
                );
            } else {
                assert!(result.is_err());
            }
            proxy.await.unwrap();
        }
    }

    #[test]
    fn legacy_official_account_can_connect_without_explicit_websocket_url() {
        let mut official = provider("official", None);
        official.kind = ProviderKind::OfficialCodex;
        official.base_url = "https://chatgpt.com/backend-api/codex/".to_string();
        let state = state_with_group(vec![official.clone(), provider("http-only", None)]);
        let candidates = websocket_candidates(&state, None).expect("candidates");
        assert_eq!(candidates.len(), 1);
        let request = websocket_request(&candidates[0], Some("Bearer test")).expect("request");
        assert_eq!(
            request.uri().to_string(),
            "wss://chatgpt.com/backend-api/codex/responses"
        );
        official.websocket_url = Some("wss://custom.example/socket".to_string());
        assert_eq!(
            effective_websocket_url(&official).as_deref(),
            Some("wss://custom.example/socket")
        );
        official.websocket_url = None;
        official.base_url = "http://localhost:8080/responses".to_string();
        assert_eq!(
            effective_websocket_url(&official).as_deref(),
            Some("ws://localhost:8080/responses")
        );
    }

    #[test]
    fn third_party_responses_provider_requires_explicit_websocket_url() {
        let relay_provider = provider("relay", None);
        assert_eq!(effective_websocket_url(&relay_provider), None);

        let mut explicit = provider(
            "relay-explicit",
            Some("wss://relay.example.com/socket".into()),
        );
        assert_eq!(
            effective_websocket_url(&explicit).as_deref(),
            Some("wss://relay.example.com/socket")
        );
        explicit.websocket_url = Some("  ".into());
        assert_eq!(effective_websocket_url(&explicit), None);
    }

    #[test]
    fn azure_websocket_uses_api_key_only_for_same_resource_wss_endpoint() {
        let mut azure = provider("azure", None);
        azure.base_url = "https://fixture.openai.azure.com/openai/v1".into();
        azure.account = Some(ProviderAccountInfo {
            auth_mode: Some("azure_api_key".into()),
            ..Default::default()
        });
        assert!(effective_websocket_url(&azure).is_none());
        azure.websocket_url = Some("wss://fixture.openai.azure.com/openai/v1/responses".into());
        let request = websocket_request(&azure, Some("Bearer azure-resource-key")).unwrap();
        assert_eq!(request.headers()["api-key"], "azure-resource-key");
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        for endpoint in [
            "ws://fixture.openai.azure.com/openai/v1/responses",
            "wss://other.openai.azure.com/openai/v1/responses",
            "wss://fixture.openai.azure.com.evil.test/openai/v1/responses",
            "wss://fixture.openai.azure.com:444/openai/v1/responses",
            "wss://fixture.openai.azure.com/openai/v1/responses?api-key=other",
        ] {
            azure.websocket_url = Some(endpoint.into());
            assert!(
                websocket_request(&azure, Some("Bearer azure-resource-key")).is_err(),
                "{endpoint}"
            );
        }
        azure.websocket_url = Some("wss://fixture.openai.azure.com/openai/v1/responses".into());
        azure.account.as_mut().unwrap().auth_mode = None;
        let request = websocket_request(&azure, Some("Bearer ordinary-token")).unwrap();
        assert_eq!(
            request.headers()[header::AUTHORIZATION],
            "Bearer ordinary-token"
        );
        assert!(!request.headers().contains_key("api-key"));
    }

    #[test]
    fn official_websocket_request_contains_identity_headers() {
        let mut provider = provider(
            "official",
            Some(
                "wss://chatgpt.com/backend-api/codex/responses?client_version=0.154.0".to_string(),
            ),
        );
        provider.kind = ProviderKind::OfficialCodex;
        provider.account = Some(ProviderAccountInfo {
            account_id: Some("account-123".to_string()),
            ..ProviderAccountInfo::default()
        });

        let request = websocket_request(&provider, Some("Bearer test-token")).expect("request");

        assert_eq!(request.uri().scheme_str(), Some("wss"));
        assert_eq!(
            request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-token")
        );
        assert_eq!(
            request
                .headers()
                .get("ChatGPT-Account-Id")
                .and_then(|value| value.to_str().ok()),
            Some("account-123")
        );
        assert_eq!(
            request
                .headers()
                .get("originator")
                .and_then(|value| value.to_str().ok()),
            Some("codex_cli_rs")
        );
        assert_eq!(
            request
                .headers()
                .get("version")
                .and_then(|value| value.to_str().ok()),
            Some("0.154.0")
        );
    }

    #[tokio::test]
    async fn official_oauth_websocket_retries_with_refreshed_account_id() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "old-access",
                    "refresh_token": "refresh-token",
                    "last_refresh": Utc::now().to_rfc3339(),
                }
            })
            .to_string(),
        )
        .expect("auth file");

        let attempts = Arc::new(AtomicUsize::new(0));
        let observed_headers = Arc::new(Mutex::new(Vec::new()));
        let upstream_state = OAuthWebSocketRetryState {
            auth_path: auth_path.clone(),
            attempts: attempts.clone(),
            observed_headers: observed_headers.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let upstream = tokio::spawn(async move {
            let app = Router::new()
                .route("/v1/responses", get(oauth_websocket_retry_handler))
                .with_state(upstream_state);
            let _ = axum::serve(listener, app).await;
        });

        let mut official = provider("official", Some(format!("ws://{address}/v1/responses")));
        official.kind = ProviderKind::OfficialCodex;
        official.auth_ref = Some(format!("file:{}", auth_path.display()));
        official.account = Some(ProviderAccountInfo {
            account_id: Some("stale-workspace".to_string()),
            ..ProviderAccountInfo::default()
        });
        let relay_state = state_with_group(vec![official.clone()]);

        let mut websocket = connect_provider_websocket(&relay_state, &official)
            .await
            .expect("OAuth retry should establish the WebSocket");
        let _ = websocket.websocket.close(None).await;

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            observed_headers
                .lock()
                .expect("observed headers")
                .as_slice(),
            [
                (
                    Some("Bearer old-access".to_string()),
                    Some("stale-workspace".to_string()),
                ),
                (
                    Some("Bearer new-access".to_string()),
                    Some("workspace-after-refresh".to_string()),
                ),
            ]
        );

        upstream.abort();
    }

    #[tokio::test]
    async fn official_oauth_websocket_refreshes_and_replays_an_in_band_401_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "old-access",
                    "refresh_token": "refresh-token",
                    "last_refresh": Utc::now().to_rfc3339(),
                }
            })
            .to_string(),
        )
        .expect("auth file");

        let connections = Arc::new(AtomicUsize::new(0));
        let observed_headers = Arc::new(Mutex::new(Vec::new()));
        let upstream_state = InBandOAuthWebSocketRetryState {
            auth_path: auth_path.clone(),
            connections: connections.clone(),
            observed_headers: observed_headers.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("upstream bind");
        let address = listener.local_addr().expect("upstream address");
        let upstream = tokio::spawn(async move {
            let app = Router::new()
                .route("/v1/responses", get(in_band_oauth_websocket_retry_handler))
                .with_state(upstream_state);
            let _ = axum::serve(listener, app).await;
        });

        let mut official = provider("official", Some(format!("ws://{address}/v1/responses")));
        official.kind = ProviderKind::OfficialCodex;
        official.auth_ref = Some(format!("file:{}", auth_path.display()));
        official.account = Some(ProviderAccountInfo {
            account_id: Some("stale-workspace".to_string()),
            ..ProviderAccountInfo::default()
        });
        let state = state_with_group(vec![official]);
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay bind");
        let relay_address = relay_listener.local_addr().expect("relay address");
        let relay = tokio::spawn(async move {
            let app = Router::new()
                .route("/v1/responses", get(responses_websocket))
                .with_state(state);
            let _ = axum::serve(relay_listener, app).await;
        });

        let (mut client, _) = connect_async(format!("ws://{relay_address}/v1/responses"))
            .await
            .expect("relay handshake");
        client
            .send(UpstreamMessage::Text(
                r#"{"type":"response.create","response":{"model":"gpt-test","input":"hello"}}"#
                    .into(),
            ))
            .await
            .expect("send request");

        let mut output = String::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("client response timeout")
                .expect("client closed")
                .expect("client websocket error");
            if let UpstreamMessage::Text(text) = message {
                output.push_str(&text);
                if text.contains("response.completed") {
                    break;
                }
            }
        }

        assert!(output.contains("after OAuth refresh"));
        assert!(!output.contains("expired access token"));
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert_eq!(
            observed_headers
                .lock()
                .expect("observed headers")
                .as_slice(),
            [
                (
                    Some("Bearer old-access".to_string()),
                    Some("stale-workspace".to_string()),
                ),
                (
                    Some("Bearer new-access".to_string()),
                    Some("workspace-after-refresh".to_string()),
                ),
            ]
        );

        let _ = client.close(None).await;
        upstream.abort();
        relay.abort();
    }

    #[test]
    fn websocket_model_allowlist_blocks_disallowed_models() {
        let allowed = vec!["model-a".to_string()];
        let ok = ClientMessage::Text(r#"{"model":"model-a"}"#.into());
        let blocked = ClientMessage::Text(r#"{"model":"model-b"}"#.into());
        let nested = ClientMessage::Text(r#"{"response":{"model":"model-b"}}"#.into());
        // 攻击载荷：顶层放合法模型掩护，嵌套字段夹带越权模型。
        let smuggled =
            ClientMessage::Text(r#"{"model":"model-a","response":{"model":"model-b"}}"#.into());
        let smuggled_session =
            ClientMessage::Text(r#"{"model":"model-a","session":{"model":"model-b"}}"#.into());
        let no_model = ClientMessage::Text(r#"{"type":"ping"}"#.into());

        assert_eq!(frame_disallowed_model(&ok, &allowed), None);
        assert_eq!(
            frame_disallowed_model(&blocked, &allowed),
            Some("model-b".to_string())
        );
        assert_eq!(
            frame_disallowed_model(&nested, &allowed),
            Some("model-b".to_string())
        );
        assert_eq!(
            frame_disallowed_model(&smuggled, &allowed),
            Some("model-b".to_string())
        );
        assert_eq!(
            frame_disallowed_model(&smuggled_session, &allowed),
            Some("model-b".to_string())
        );
        assert_eq!(frame_disallowed_model(&no_model, &allowed), None);
        assert_eq!(frame_disallowed_model(&blocked, &[]), None);
    }

    #[test]
    fn official_websocket_frames_normalize_cross_provider_input_item_ids() {
        let message = ClientMessage::Text(
            r#"{"type":"response.create","response":{"model":"gpt-test","input":[{"type":"custom_tool_call","id":"item_99fb83474df510b04e475dc5","call_id":"call_1","name":"exec","input":""}]}}"#
                .into(),
        );

        let UpstreamMessage::Text(text) = client_to_upstream(message, &ProviderKind::OfficialCodex)
        else {
            panic!("expected text frame");
        };
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            value["response"]["input"][0]["id"],
            "ctc_99fb83474df510b04e475dc5"
        );
    }

    #[test]
    fn websocket_frames_rewrite_nested_models_but_preserve_ultra_effort() {
        let mut provider = provider("relay", None);
        provider
            .model_map
            .insert("gpt-5.6-sol".to_string(), "upstream-model".to_string());
        let message = ClientMessage::Text(
            r#"{"type":"response.create","model":"gpt-5.6-sol","response":{"model":"gpt-5.6-sol","reasoning":{"effort":"ultra"}},"session":{"model":"gpt-5.6-sol"},"reasoning_effort":"ultra"}"#.into(),
        );

        let UpstreamMessage::Text(text) =
            client_to_upstream_for_provider(message, &provider, false, None)
        else {
            panic!("expected text frame");
        };
        let value: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["model"], "upstream-model");
        assert_eq!(value["response"]["model"], "upstream-model");
        assert_eq!(value["session"]["model"], "upstream-model");
        assert_eq!(value["reasoning_effort"], "ultra");
        assert_eq!(value["response"]["reasoning"]["effort"], "ultra");
    }

    #[test]
    fn compatible_websocket_frames_preserve_provider_specific_item_ids() {
        let original = r#"{"type":"response.create","response":{"input":[{"type":"custom_tool_call","id":"item_custom"}]}}"#;
        let message = ClientMessage::Text(original.into());

        let UpstreamMessage::Text(text) =
            client_to_upstream(message, &ProviderKind::OpenAiCompatible)
        else {
            panic!("expected text frame");
        };
        assert_eq!(text.as_str(), original);
    }

    #[test]
    fn websocket_client_authentication_enforces_configured_api_keys() {
        let state = state_with_group(Vec::new());
        state
            .store
            .update(|config| {
                config.relay.require_api_key = true;
                Ok(())
            })
            .expect("strict mode");
        let secret = state
            .api_service
            .create_client(ApiClientCreate {
                name: "WebSocket test".to_string(),
                allowed_models: Vec::new(),
            })
            .expect("client");

        let missing =
            authenticate_websocket_client(&state, &HeaderMap::new()).expect_err("missing key");
        assert_eq!(missing.status, StatusCode::UNAUTHORIZED);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Bearer {}", secret.api_key))
                .expect("header"),
        );
        authenticate_websocket_client(&state, &headers).expect("valid key");
    }

    #[test]
    fn websocket_takeover_token_is_trusted_only_on_loopback() {
        let state = state_with_group(Vec::new());
        state
            .store
            .update(|config| {
                config.relay.require_api_key = true;
                Ok(())
            })
            .expect("strict mode");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer CODEX_COMPANION_RELAY"),
        );

        authenticate_websocket_client(&state, &headers).expect("loopback Codex token");

        let public =
            RelayState::new_with_api_key_floor(state.store.clone(), reqwest::Client::new(), true);
        let error = authenticate_websocket_client(&public, &headers)
            .expect_err("public listener must reject the fixed local token");
        assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn websocket_authentication_honors_the_runtime_api_key_floor() {
        let state = state_with_group(Vec::new());
        let state =
            RelayState::new_with_api_key_floor(state.store.clone(), reqwest::Client::new(), true);
        assert!(!state.store.load().expect("config").relay.require_api_key);

        let missing =
            authenticate_websocket_client(&state, &HeaderMap::new()).expect_err("missing key");
        assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn websocket_session_preference_prioritizes_a_group_candidate() {
        let state = state_with_group(vec![
            provider("a", Some("ws://127.0.0.1:1/a".to_string())),
            provider("b", Some("ws://127.0.0.1:1/b".to_string())),
        ]);
        let candidates = websocket_candidates(&state, Some("b")).expect("candidates");
        assert_eq!(
            candidates
                .iter()
                .map(|provider| provider.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"]
        );

        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("thread-b"));
        assert_eq!(websocket_session_id(&headers).as_deref(), Some("thread-b"));

        headers.insert("x-amp-thread-id", HeaderValue::from_static("thread-amp"));
        headers.insert(
            "x-client-request-id",
            HeaderValue::from_static("request-id"),
        );
        assert_eq!(websocket_session_id(&headers).as_deref(), Some("thread-b"));

        headers.remove("x-session-id");
        assert_eq!(
            websocket_session_id(&headers).as_deref(),
            Some("thread-amp")
        );
    }

    #[test]
    fn websocket_candidates_keep_api_key_quota_failures_retryable() {
        let state = state_with_group(vec![
            provider("invalid", Some("ws://127.0.0.1:1/invalid".to_string())),
            provider("cooling", Some("ws://127.0.0.1:1/cooling".to_string())),
            provider("quota", Some("ws://127.0.0.1:1/quota".into())),
            provider("healthy", Some("ws://127.0.0.1:1/healthy".to_string())),
        ]);
        state
            .store
            .update(|config| {
                config.health.insert(
                    "invalid".to_string(),
                    codex_companion_core::ProviderHealth {
                        status: HealthStatusKind::AuthFailed,
                        last_failure_kind: Some(HealthFailureKind::AuthFailed),
                        ..Default::default()
                    },
                );
                config.health.insert(
                    "cooling".to_string(),
                    codex_companion_core::ProviderHealth {
                        status: HealthStatusKind::Cooldown,
                        cooldown_until: Some(chrono::Utc::now() + chrono::Duration::minutes(1)),
                        last_failure_kind: Some(HealthFailureKind::RateLimited),
                        ..Default::default()
                    },
                );
                config.health.insert(
                    "quota".into(),
                    codex_companion_core::ProviderHealth {
                        status: HealthStatusKind::QuotaExhausted,
                        last_failure_kind: Some(HealthFailureKind::QuotaExhausted),
                        cooldown_until: Some(chrono::Utc::now() + chrono::Duration::minutes(1)),
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .expect("health");

        let candidates = websocket_candidates(&state, None).expect("candidates");

        assert_eq!(
            candidates
                .iter()
                .map(|provider| provider.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cooling", "quota", "healthy"]
        );
    }

    #[test]
    fn websocket_candidates_repair_legacy_auth_misclassification() {
        let state = state_with_group(vec![provider(
            "legacy",
            Some("ws://127.0.0.1:1/legacy".to_string()),
        )]);
        state
            .store
            .update(|config| {
                config.health.insert(
                    "legacy".to_string(),
                    codex_companion_core::ProviderHealth {
                        status: HealthStatusKind::AuthFailed,
                        last_error: Some("content policy violation".to_string()),
                        last_failure_kind: Some(HealthFailureKind::AuthFailed),
                        ..Default::default()
                    },
                );
                Ok(())
            })
            .expect("legacy health");

        let candidates = websocket_candidates(&state, None).expect("candidates");

        assert_eq!(
            candidates
                .iter()
                .map(|provider| provider.id.as_str())
                .collect::<Vec<_>>(),
            vec!["legacy"]
        );
        assert_eq!(
            state
                .store
                .load()
                .expect("config")
                .health
                .get("legacy")
                .map(|health| health.status.clone()),
            Some(HealthStatusKind::Unknown)
        );
    }

    #[tokio::test]
    async fn busy_preferred_websocket_account_is_not_rotated() {
        let p = provider("preferred", Some("ws://127.0.0.1:1/v1/responses".into()));
        let state = state_with_group(vec![
            p.clone(),
            provider("other", Some("ws://127.0.0.1:1/v1/responses".into())),
        ]);
        state
            .store
            .update(|config| {
                config.relay.account_protection.max_account_concurrency = 1;
                Ok(())
            })
            .unwrap();
        let _held = state.account_concurrency.acquire(&p, 1, 0).await.unwrap();
        let candidates = websocket_candidates(&state, Some("preferred")).unwrap();
        let error = connect_candidate_websocket_from(
            &state,
            &candidates,
            0,
            None,
            &mut None,
            Some("preferred"),
            true,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error, "account_concurrency_exceeded");
        assert!(state.store.load().unwrap().health.is_empty());
    }

    #[test]
    fn websocket_inherits_model_without_losing_response_context() {
        let frame = ClientMessage::Text(json!({"type":"response.create","response":{"input":[{"role":"user","content":"keep"}],"previous_response_id":"resp_old","reasoning":{"effort":"ultra"}}}).to_string().into());
        let updated = inherit_session_model(frame, Some("gpt-session"));
        assert_eq!(frame_model(&updated).as_deref(), Some("gpt-session"));
        let ClientMessage::Text(text) = updated else {
            panic!()
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["response"]["previous_response_id"], "resp_old");
        assert_eq!(value["response"]["reasoning"]["effort"], "ultra");
        assert_eq!(value["response"]["input"][0]["content"], "keep");
    }

    #[test]
    fn websocket_exclusions_check_every_nested_model() {
        let p = provider("a", Some("ws://127.0.0.1:1/v1/responses".into()));
        let state = state_with_group(vec![p.clone()]);
        state
            .store
            .update(|config| {
                config
                    .relay
                    .account_protection
                    .excluded_models
                    .push("blocked*".into());
                Ok(())
            })
            .unwrap();
        for payload in [
            json!({"type":"response.create","model":"allowed","response":{"model":"blocked"}}),
            json!({"type":"session.update","model":"allowed","session":{"model":"blocked"}}),
            json!({"type":"response.create"}),
        ] {
            assert!(!websocket_provider_available(
                &state,
                &p,
                Some(&ClientMessage::Text(payload.to_string().into()))
            ));
        }
    }

    #[tokio::test]
    async fn websocket_connection_falls_back_to_the_next_candidate() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut websocket = accept_async(stream).await.expect("handshake");
            let _ = websocket.close(None).await;
        });
        let state = state_with_group(vec![
            provider(
                "unavailable",
                Some("ws://127.0.0.1:1/v1/responses".to_string()),
            ),
            provider("healthy", Some(format!("ws://{addr}/v1/responses"))),
        ]);
        let candidates = websocket_candidates(&state, None).expect("candidates");

        let (selected, mut upstream) = connect_candidate_websocket(&state, candidates)
            .await
            .expect("fallback connection");

        assert_eq!(selected.id, "healthy");
        let _ = upstream.close(None).await;
        server.await.expect("server");
    }

    #[tokio::test]
    async fn websocket_history_preload_hides_acks_and_never_replays_unknown_outcomes() {
        for reject in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let upstream = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let mut count = 0;
                let mut items = 0;
                loop {
                    let Some(Ok(UpstreamMessage::Text(text))) = socket.next().await else {
                        panic!("missing history chunk")
                    };
                    assert!(text.len() < crate::websocket_history::MESSAGE_LIMIT);
                    let value: Value = serde_json::from_str(&text).unwrap();
                    let body = value.get("response").unwrap_or(&value);
                    items += body["input"].as_array().unwrap().len();
                    if count > 0 {
                        assert_eq!(body["previous_response_id"], format!("seed-{}", count - 1));
                    }
                    let preload = body["generate"] == false;
                    if reject {
                        socket.send(UpstreamMessage::Text(json!({"type":"response.completed","response":{"id":"ambiguous","status":"completed","output":[]}}).to_string().into())).await.unwrap();
                        let next =
                            tokio::time::timeout(Duration::from_secs(2), socket.next()).await;
                        assert!(!matches!(next, Ok(Some(Ok(UpstreamMessage::Text(_))))));
                        return;
                    }
                    let mut response = json!({"type":"response.completed","response":{"id":format!("seed-{count}"),"status":"completed","output":[],"usage":{"output_tokens":0}}});
                    if preload {
                        response["response"]["generate"] = json!(false);
                    }
                    socket
                        .send(UpstreamMessage::Text(response.to_string().into()))
                        .await
                        .unwrap();
                    count += 1;
                    if !preload {
                        assert!(count > 2);
                        assert_eq!(items, 9);
                        return;
                    }
                }
            });
            let state = state_with_group(vec![provider(
                "a",
                Some(format!("ws://{address}/v1/responses")),
            )]);
            let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay_address = relay_listener.local_addr().unwrap();
            let app = Router::new()
                .route("/v1/responses", get(responses_websocket))
                .with_state(state);
            let relay =
                tokio::spawn(async move { axum::serve(relay_listener, app).await.unwrap() });
            let (mut client, _) = connect_async(format!("ws://{relay_address}/v1/responses"))
                .await
                .unwrap();
            let request = json!({"type":"response.create","model":"gpt-test","input":(0..9).map(|_|json!({"role":"user","content":"x".repeat(4*1024*1024)})).collect::<Vec<_>>()});
            client
                .send(UpstreamMessage::Text(request.to_string().into()))
                .await
                .unwrap();
            let frame = loop {
                let next = tokio::time::timeout(Duration::from_secs(30), client.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if let UpstreamMessage::Text(text) = next {
                    break text;
                }
            };
            let event: Value = serde_json::from_str(&frame).unwrap();
            if reject {
                assert_eq!(event["type"], "response.failed");
            } else {
                assert_eq!(event["type"], "response.completed");
                assert!(event["response"].get("generate").is_none());
            }
            let _ = client.close(None).await;
            upstream.await.unwrap();
            relay.abort();
        }
    }

    #[tokio::test]
    async fn websocket_recovers_explicit_encrypted_rejection_on_same_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            for index in 0..2 {
                let Some(Ok(UpstreamMessage::Text(text))) = socket.next().await else {
                    panic!()
                };
                assert_eq!(text.contains("encrypted_content"), index == 0);
                let response = if index == 0 {
                    json!({"type":"response.failed","response":{"error":{"code":"invalid_encrypted_content","message":"invalid_encrypted_content"}}})
                } else {
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}})
                };
                socket
                    .send(UpstreamMessage::Text(response.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let state = state_with_group(vec![provider(
            "a",
            Some(format!("ws://{address}/v1/responses")),
        )]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state);
        let relay = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut client, _) = connect_async(format!("ws://{address}/v1/responses"))
            .await
            .unwrap();
        client.send(UpstreamMessage::Text(json!({"type":"response.create","model":"gpt-test","input":[{"role":"user","content":"task"},{"type":"reasoning","encrypted_content":"opaque"}]}).to_string().into())).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(frame.into_text().unwrap().contains("response.completed"));
        let _ = client.close(None).await;
        upstream.await.unwrap();
        relay.abort();
    }

    #[tokio::test]
    async fn websocket_replays_pre_output_failure_on_the_next_provider() {
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("first bind");
        let first_addr = first_listener.local_addr().expect("first address");
        let first = tokio::spawn(async move {
            let (stream, _) = first_listener.accept().await.expect("first accept");
            let mut websocket = accept_async(stream).await.expect("first handshake");
            let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                panic!("first provider did not receive response.create");
            };
            assert!(frame.contains("response.create"));
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.failed","response":{"status":"failed","error":{"status":429,"message":"upstream capacity temporarily unavailable"}}}"#.into(),
                ))
                .await
                .expect("send failure");
            let _ = websocket.close(None).await;
        });

        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("second bind");
        let second_addr = second_listener.local_addr().expect("second address");
        let second = tokio::spawn(async move {
            let (stream, _) = second_listener.accept().await.expect("second accept");
            let mut websocket = accept_async(stream).await.expect("second handshake");
            let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                panic!("second provider did not receive replay");
            };
            assert!(frame.contains("response.create"));
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.output_text.delta","delta":"from second"}"#.into(),
                ))
                .await
                .expect("send output");
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":80}}}}"#.into(),
                ))
                .await
                .expect("send completed");
        });

        let state = state_with_group(vec![
            provider("first", Some(format!("ws://{first_addr}/v1/responses"))),
            provider("second", Some(format!("ws://{second_addr}/v1/responses"))),
        ]);
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay bind");
        let relay_addr = relay_listener.local_addr().expect("relay address");
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state.clone());
        let relay = tokio::spawn(async move {
            let _ = axum::serve(relay_listener, app).await;
        });

        let mut request = format!("ws://{relay_addr}/v1/responses")
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("session_id", HeaderValue::from_static("usage-websocket"));
        let (mut client, _) = connect_async(request).await.expect("relay handshake");
        client
            .send(UpstreamMessage::Text(
                r#"{"type":"response.create","response":{"model":"gpt-test","input":"hello"}}"#
                    .into(),
            ))
            .await
            .expect("send request");

        let mut output = String::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("client response timeout")
                .expect("client closed")
                .expect("client websocket error");
            if let UpstreamMessage::Text(text) = message {
                output.push_str(&text);
                if text.contains("response.completed") {
                    break;
                }
            }
        }
        let mut events = vec![codex_companion_core::TokenUsageEvent {
            session_id: Some("usage-websocket".into()),
            timestamp: Some(Utc::now().to_rfc3339()),
            input_tokens: 20,
            cached_input_tokens: 80,
            output_tokens: 20,
            ..Default::default()
        }];
        codex_companion_core::apply_usage_attribution(&state.store.data_dir(), &mut events)
            .expect("attribute");
        assert_eq!(events[0].provider_id.as_deref(), Some("second"));
        assert!(output.contains("from second"));
        assert!(!output.contains("upstream capacity temporarily unavailable"));
        assert_eq!(
            state
                .store
                .load()
                .expect("config")
                .health
                .get("first")
                .and_then(|health| health.last_failure_kind.clone()),
            Some(codex_companion_core::HealthFailureKind::RateLimited)
        );

        let _ = client.close(None).await;
        first.await.expect("first provider task");
        second.await.expect("second provider task");
        relay.abort();
    }

    #[tokio::test]
    async fn websocket_replays_pre_output_disconnect_on_the_next_provider() {
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("first bind");
        let first_addr = first_listener.local_addr().expect("first address");
        let first = tokio::spawn(async move {
            let (stream, _) = first_listener.accept().await.expect("first accept");
            let mut websocket = accept_async(stream).await.expect("first handshake");
            let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                panic!("first provider did not receive response.create");
            };
            assert!(frame.contains("response.create"));
            websocket.close(None).await.expect("close first provider");
        });

        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("second bind");
        let second_addr = second_listener.local_addr().expect("second address");
        let second = tokio::spawn(async move {
            let (stream, _) = second_listener.accept().await.expect("second accept");
            let mut websocket = accept_async(stream).await.expect("second handshake");
            let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                panic!("second provider did not receive replay");
            };
            assert!(frame.contains("response.create"));
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.output_text.delta","delta":"from second after disconnect"}"#
                        .into(),
                ))
                .await
                .expect("send output");
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.completed","response":{"status":"completed"}}"#.into(),
                ))
                .await
                .expect("send completed");
        });

        let state = state_with_group(vec![
            provider("first", Some(format!("ws://{first_addr}/v1/responses"))),
            provider("second", Some(format!("ws://{second_addr}/v1/responses"))),
        ]);
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay bind");
        let relay_addr = relay_listener.local_addr().expect("relay address");
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state);
        let relay = tokio::spawn(async move {
            let _ = axum::serve(relay_listener, app).await;
        });

        let (mut client, _) = connect_async(format!("ws://{relay_addr}/v1/responses"))
            .await
            .expect("relay handshake");
        client
            .send(UpstreamMessage::Text(
                r#"{"type":"response.create","response":{"model":"gpt-test","input":"hello"}}"#
                    .into(),
            ))
            .await
            .expect("send request");

        let mut output = String::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("client response timeout")
                .expect("client closed")
                .expect("client websocket error");
            if let UpstreamMessage::Text(text) = message {
                output.push_str(&text);
                if text.contains("response.completed") {
                    break;
                }
            }
        }
        assert!(output.contains("from second after disconnect"));
        assert!(!output.contains("response.failed"));

        let _ = client.close(None).await;
        first.await.expect("first provider task");
        second.await.expect("second provider task");
        relay.abort();
    }

    #[tokio::test]
    async fn websocket_rebuilds_continuation_with_restored_tool_receipts_and_model_policy() {
        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let first = tokio::spawn(async move {
            let (stream, _) = listener_a.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            socket.send(UpstreamMessage::Text(json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_read","call_id":"call_read","name":"read","arguments":""}}).to_string().into())).await.unwrap();
            socket.send(UpstreamMessage::Text(json!({"type":"response.completed","response":{"id":"previous","status":"completed","output":[{"role":"assistant","content":[{"type":"output_text","text":"first answer"}]},{"type":"function_call","id":"fc_read","arguments":"{}"}]}}).to_string().into())).await.unwrap();
            // Remain connected until the relay applies the updated account policy.
            let _ = socket.next().await;
        });
        let second = tokio::spawn(async move {
            let (stream, _) = listener_b.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let value: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(value["model"], "gpt-test");
            assert!(value.get("previous_response_id").is_none());
            assert_eq!(value["input"].as_array().unwrap().len(), 6);
            assert_eq!(value["input"][0]["content"], "first task");
            assert_eq!(value["input"][1]["content"][0]["text"], "first answer");
            assert_eq!(value["input"][2]["name"], "read");
            assert_eq!(value["input"][2]["call_id"], "call_read");
            assert_eq!(value["input"][3]["content"], "interleaved message");
            assert_eq!(value["input"][4]["call_id"], "call_read");
            assert_eq!(value["input"][4]["output"], "late read result");
            assert_eq!(value["input"][5]["content"], "continue");
            socket.send(UpstreamMessage::Text(json!({"type":"response.completed","response":{"id":"next","status":"completed","output":[]}}).to_string().into())).await.unwrap();
        });
        let state = state_with_group(vec![
            provider("a", Some(format!("ws://{addr_a}/v1/responses"))),
            provider("b", Some(format!("ws://{addr_b}/v1/responses"))),
        ]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state.clone());
        let relay = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/v1/responses"))
            .await
            .unwrap();
        client.send(UpstreamMessage::Text(json!({"type":"response.create","model":"gpt-test","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}],"input":[{"role":"user","content":"first task"}]}).to_string().into())).await.unwrap();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let event: Value = serde_json::from_str(&frame).unwrap();
            if event["type"] == "response.completed" {
                assert_eq!(event["response"]["output"][1]["name"], "read");
                assert_eq!(event["response"]["output"][1]["call_id"], "call_read");
                break;
            }
        }
        state
            .store
            .update(|config| {
                config
                    .relay
                    .account_protection
                    .providers
                    .entry("a".into())
                    .or_default()
                    .excluded_models
                    .push("gpt-test".into());
                Ok(())
            })
            .unwrap();
        client.send(UpstreamMessage::Text(json!({"type":"response.create","model":"gpt-test","previous_response_id":"previous","input":[{"role":"assistant","content":"interleaved message"},{"type":"function_call_output","call_id":"call_read","output":"late read result"},{"role":"user","content":"continue"}]}).to_string().into())).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(frame.into_text().unwrap().contains("next"));
        let _ = client.close(None).await;
        first.await.unwrap();
        second.await.unwrap();
        relay.abort();
    }

    #[test]
    fn missing_parent_cannot_be_replayed_on_a_new_connection() {
        let mut pending = PendingWebSocketResponse::default();
        pending.begin(ClientMessage::Text(json!({"type":"response.create","previous_response_id":"unknown","input":[{"role":"user","content":"delta only"}]}).to_string().into()));
        assert!(!pending.can_replay());
    }

    #[tokio::test]
    async fn websocket_returns_unreplayable_failure_without_waiting_or_switching_accounts() {
        for (previous, error, expected_code) in [
            (
                Some("unknown"),
                json!({"code":"previous_response_not_found","message":"Previous response not found","status":400}),
                "previous_response_not_found",
            ),
            (
                None,
                json!({"code":"context_length_exceeded","message":"Maximum context length exceeded","status":400}),
                "context_length_exceeded",
            ),
            (
                None,
                json!({"code":"payload_too_large","message":"Request payload too large","status":413}),
                "request_too_large",
            ),
        ] {
            let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let first_addr = first_listener.local_addr().unwrap();
            let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let second_addr = second_listener.local_addr().unwrap();
            let first = tokio::spawn(async move {
                let (stream, _) = first_listener.accept().await.unwrap();
                let mut socket = accept_async(stream).await.unwrap();
                let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
                let request: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(
                    request.get("previous_response_id").and_then(Value::as_str),
                    previous
                );
                socket.send(UpstreamMessage::Text(json!({"type":"response.created","response":{"id":"failed-request","status":"in_progress"}}).to_string().into())).await.unwrap();
                socket.send(UpstreamMessage::Text(json!({"type":"response.failed","response":{"id":"failed-request","status":"failed","error":error}}).to_string().into())).await.unwrap();
                // Keep the socket open so only the explicit failure ends the request.
                let _ = socket.next().await;
            });
            let state = state_with_group(vec![
                provider("first", Some(format!("ws://{first_addr}/v1/responses"))),
                provider("second", Some(format!("ws://{second_addr}/v1/responses"))),
            ]);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new()
                .route("/v1/responses", get(responses_websocket))
                .with_state(state);
            let relay = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let (mut client, _) = connect_async(format!("ws://{address}/v1/responses"))
                .await
                .unwrap();
            let mut request = json!({"type":"response.create","model":"gpt-test","input":"preserve the original input"});
            if let Some(previous) = previous {
                request["previous_response_id"] = json!(previous);
            }
            client
                .send(UpstreamMessage::Text(request.to_string().into()))
                .await
                .unwrap();
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(2), client.next())
                    .await
                    .expect("explicit failure must be delivered immediately")
                    .unwrap()
                    .unwrap()
                    .into_text()
                    .unwrap();
                let event: Value = serde_json::from_str(&frame).unwrap();
                if event["type"] == "response.failed" {
                    assert_eq!(event["response"]["error"]["code"], expected_code);
                    break;
                }
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(100), second_listener.accept())
                    .await
                    .is_err()
            );
            let _ = client.close(None).await;
            first.await.unwrap();
            relay.abort();
        }
    }

    #[tokio::test]
    async fn websocket_cold_reconnect_rejects_opaque_history_without_using_another_account() {
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_addr = first_listener.local_addr().unwrap();
        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second_addr = second_listener.local_addr().unwrap();
        let (closed_sender, closed_receiver) = tokio::sync::oneshot::channel();
        let first = tokio::spawn(async move {
            let (stream, _) = first_listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            socket.send(UpstreamMessage::Text(json!({"type":"response.completed","response":{"id":"first","status":"completed","output":[]}}).to_string().into())).await.unwrap();
            socket.close(None).await.unwrap();
            // Wait for the relay to consume the close and drop its upstream.
            let _ = socket.next().await;
            let _ = closed_sender.send(());
        });
        let state = state_with_group(vec![
            provider("first", Some(format!("ws://{first_addr}/v1/responses"))),
            provider("second", Some(format!("ws://{second_addr}/v1/responses"))),
        ]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state);
        let relay = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (mut client, _) = connect_async(format!("ws://{address}/v1/responses"))
            .await
            .unwrap();
        client
            .send(UpstreamMessage::Text(
                json!({"type":"response.create","model":"gpt-test","input":"first task"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap();
        assert!(completed.contains("response.completed"));
        tokio::time::timeout(Duration::from_secs(5), closed_receiver)
            .await
            .unwrap()
            .unwrap();
        first.await.unwrap();

        for opaque in [
            json!({"type":"reasoning","encrypted_content":"original-account-ciphertext"}),
            json!({"type":"function_call","encrypted_function_args":"original-account-arguments"}),
            json!({"type":"item_reference","id":"original-account-item"}),
        ] {
            client.send(UpstreamMessage::Text(json!({"type":"response.create","model":"gpt-test","input":[{"role":"user","content":"full original history"},opaque]}).to_string().into())).await.unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let event: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(event["type"], "response.failed");
            assert!(event["response"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("无法安全重建完整历史"));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second_listener.accept())
                .await
                .is_err()
        );
        let _ = client.close(None).await;
        relay.abort();
    }

    #[tokio::test]
    async fn websocket_reconnects_after_upstream_closes_between_responses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("provider bind");
        let provider_addr = listener.local_addr().expect("provider address");
        let provider_server = tokio::spawn(async move {
            for (input, output) in [
                ("first request", "first output"),
                ("second request", "second output"),
            ] {
                let (stream, _) = listener.accept().await.expect("provider accept");
                let mut websocket = accept_async(stream).await.expect("provider handshake");
                let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                    panic!("provider did not receive response.create");
                };
                assert!(frame.contains(input));
                websocket
                    .send(UpstreamMessage::Text(
                        format!(r#"{{"type":"response.output_text.delta","delta":"{output}"}}"#)
                            .into(),
                    ))
                    .await
                    .expect("send output");
                websocket
                    .send(UpstreamMessage::Text(
                        r#"{"type":"response.completed","response":{"status":"completed"}}"#.into(),
                    ))
                    .await
                    .expect("send completed");
                websocket.close(None).await.expect("close provider");
            }
        });

        let state = state_with_group(vec![provider(
            "only",
            Some(format!("ws://{provider_addr}/v1/responses")),
        )]);
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay bind");
        let relay_addr = relay_listener.local_addr().expect("relay address");
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state);
        let relay = tokio::spawn(async move {
            let _ = axum::serve(relay_listener, app).await;
        });

        let (mut client, _) = connect_async(format!("ws://{relay_addr}/v1/responses"))
            .await
            .expect("relay handshake");
        for (input, expected_output) in [
            ("first request", "first output"),
            ("second request", "second output"),
        ] {
            client
                .send(UpstreamMessage::Text(
                    format!(
                        r#"{{"type":"response.create","response":{{"model":"gpt-test","input":"{input}"}}}}"#
                    )
                    .into(),
                ))
                .await
                .expect("send request");
            let mut output = String::new();
            loop {
                let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                    .await
                    .expect("client response timeout")
                    .expect("client closed")
                    .expect("client websocket error");
                if let UpstreamMessage::Text(text) = message {
                    output.push_str(&text);
                    if text.contains("response.completed") {
                        break;
                    }
                }
            }
            assert!(output.contains(expected_output));
        }

        let _ = client.close(None).await;
        provider_server.await.expect("provider task");
        relay.abort();
    }

    #[tokio::test]
    async fn websocket_does_not_replay_after_visible_output_disconnect() {
        let first_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("first bind");
        let first_addr = first_listener.local_addr().expect("first address");
        let first = tokio::spawn(async move {
            let (stream, _) = first_listener.accept().await.expect("first accept");
            let mut websocket = accept_async(stream).await.expect("first handshake");
            let Some(Ok(UpstreamMessage::Text(frame))) = websocket.next().await else {
                panic!("first provider did not receive response.create");
            };
            assert!(frame.contains("response.create"));
            websocket
                .send(UpstreamMessage::Text(
                    r#"{"type":"response.output_text.delta","delta":"partial output"}"#.into(),
                ))
                .await
                .expect("send output");
            websocket.close(None).await.expect("close first provider");
        });

        let second_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("second bind");
        let second_addr = second_listener.local_addr().expect("second address");
        let second_was_used = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_millis(300), second_listener.accept())
                .await
                .is_ok()
        });

        let state = state_with_group(vec![
            provider("first", Some(format!("ws://{first_addr}/v1/responses"))),
            provider("second", Some(format!("ws://{second_addr}/v1/responses"))),
        ]);
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay bind");
        let relay_addr = relay_listener.local_addr().expect("relay address");
        let app = Router::new()
            .route("/v1/responses", get(responses_websocket))
            .with_state(state);
        let relay = tokio::spawn(async move {
            let _ = axum::serve(relay_listener, app).await;
        });

        let (mut client, _) = connect_async(format!("ws://{relay_addr}/v1/responses"))
            .await
            .expect("relay handshake");
        client
            .send(UpstreamMessage::Text(
                r#"{"type":"response.create","response":{"model":"gpt-test","input":"hello"}}"#
                    .into(),
            ))
            .await
            .expect("send request");

        let mut output = String::new();
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), client.next())
                .await
                .expect("client response timeout")
                .expect("client closed")
                .expect("client websocket error");
            if let UpstreamMessage::Text(text) = message {
                output.push_str(&text);
                if text.contains("response.failed") {
                    break;
                }
            }
        }
        assert!(output.contains("partial output"));
        assert!(output.contains("response.failed"));
        assert!(!second_was_used.await.expect("second listener task"));

        let _ = client.close(None).await;
        first.await.expect("first provider task");
        relay.abort();
    }
    #[test]
    fn session_tools_and_lite_flags_survive_until_websocket_output_restoration() {
        let mut tools = None;
        inherit_session_tools(ClientMessage::Text(json!({"type":"session.update","session":{"tools":[{"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"wait_agent"}]}]}}).to_string().into()), &mut tools, true);
        let request = inherit_session_tools(
            ClientMessage::Text(
                json!({"type":"response.create","response":{"client_metadata":"invalid"}})
                    .to_string()
                    .into(),
            ),
            &mut tools,
            true,
        );
        let mut pending = PendingWebSocketResponse::default();
        pending.begin(request);
        let mut item = json!({"type":"function_call","name":"collaboration-optimize__wait_agent","arguments":"opaque"});
        assert!(pending.tool_identity.restore(&mut item));
        assert_eq!(item["name"], "wait_agent");
        assert_eq!(item["namespace"], "collaboration");
        assert_eq!(item["arguments"], "opaque");
    }
}
