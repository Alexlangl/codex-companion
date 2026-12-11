use crate::api_service::ApiServiceStore;
use crate::tool_identity::ToolIdentity;
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::Response,
};
use bytes::Bytes;
use codex_companion_core::{
    provider_base_url_is_endpoint, provider_endpoint_is_chat_completions, redact_sensitive_text,
    ConfigStore, ProviderConfig, ProviderKind,
};
use codex_companion_health::{classify_failure, mark_failure, FailureClassification};
use codex_companion_provider::{
    ensure_agent_identity_authorization,
    ensure_codex_auth_snapshot_with_status_detailed_with_client, is_agent_identity_task_invalid,
    provider_uses_agent_identity, provider_uses_codex_oauth, redact_agent_identity_body,
    refresh_codex_auth_snapshot_after_unauthorized_detailed_with_client, resolve_auth_token,
    CodexOAuthError,
};
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};

use std::{fmt, io, time::Duration};
use tokio::time::Instant;

// Long-context generation/compaction can be silent while the upstream is working.
// Keep an inactivity limit and a separate cap for metadata-only streams.
const STREAM_PREFLIGHT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
// Preserve fast failover, but do not hide a live SSE stream from the client's
// idle timer while waiting for visible output (notably during compaction).
const STREAM_PREFLIGHT_MAX_HOLD: Duration = Duration::from_secs(10);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const STREAM_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const STREAM_KEEPALIVE: &[u8] = b"event: keepalive\ndata: {\"type\":\"keepalive\"}\n\n";
const MAX_STREAM_PREFLIGHT_BYTES: usize = MAX_SSE_FRAME_BYTES;
pub(crate) const MAX_SSE_FRAME_BYTES: usize = 50 * 1024 * 1024;
const MAX_CHAT_SSE_FRAME_BYTES: usize = 4 * 1024 * 1024;
// Non-streaming bridges materialize their complete response. Do not impose a
// total response cap; individual SSE frames remain bounded independently.
const MAX_BUFFERED_SUCCESS_RESPONSE_BYTES: usize = usize::MAX;
// Retain generated text and tool arguments until terminal Responses events.
const MAX_CHAT_SSE_RETAINED_OUTPUT_BYTES: usize = MAX_BUFFERED_SUCCESS_RESPONSE_BYTES;
// Backpressure drains queued output between upstream reads. Total generated
// output may exceed the per-frame bound.
const MAX_CHAT_SSE_PENDING_OUTPUT_BYTES: usize = usize::MAX;
const MAX_UPSTREAM_ERROR_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_UPSTREAM_ERROR_MESSAGE_CHARS: usize = 512;
const CODEX_RESPONSES_LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
const UPSTREAM_ERROR_RESPONSE_TRUNCATED: &[u8] = b"\n[upstream error response truncated]\n";
const UPSTREAM_ERROR_RESPONSE_OMITTED: &[u8] =
    b"[upstream error response omitted: exceeded 128 KiB limit]";

pub(crate) struct UpstreamResponse {
    response: Option<reqwest::Response>,
    buffered_body: Option<Bytes>,
    prefetched_body: VecDeque<Bytes>,
    opaque_event_stream: bool,
    cached_preflight: Option<Result<(), StreamPreflightError>>,
    inline_compaction: bool,
    status: StatusCode,
    headers: HeaderMap,
    oauth_refresh_error: Option<String>,
    oauth_refresh_failure: Option<FailureClassification>,
    transform: ResponseTransform,
    tool_context: ChatToolContext,
    tool_identity: ToolIdentity,
    chat_messages: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamPreflightError {
    Network(String),
    Protocol(String),
    Semantic(String),
}

impl StreamPreflightError {
    pub(crate) fn retry_after_seconds(&self) -> Option<u64> {
        match self {
            Self::Semantic(message) => codex_companion_health::failure_retry_after_seconds(message),
            _ => None,
        }
    }
    pub(crate) fn classification_text(&self) -> String {
        match self {
            Self::Network(message) => format!("upstream network failure: {message}"),
            Self::Protocol(message) | Self::Semantic(message) => {
                format!("upstream semantic failure: {message}")
            }
        }
    }
}

impl fmt::Display for StreamPreflightError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(message) => write!(formatter, "stream 输出前上游网络失败：{message}"),
            Self::Protocol(message) => write!(formatter, "stream 输出前上游响应无效：{message}"),
            Self::Semantic(message) => write!(formatter, "stream 输出前上游语义失败：{message}"),
        }
    }
}

impl UpstreamResponse {
    pub(crate) async fn filter_model_catalog(
        &mut self,
        policy: &codex_companion_core::AccountProtection,
        provider: &ProviderConfig,
        codex_catalog: bool,
        api_service: &ApiServiceStore,
    ) -> Result<(), String> {
        let cache_plan_catalog = codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider);
        let cache_account_catalog =
            cache_plan_catalog || provider.kind == ProviderKind::OfficialCodex;
        if !cache_account_catalog
            && !codex_catalog
            && policy.excluded_models.is_empty()
            && policy
                .providers
                .get(&provider.id)
                .is_none_or(|p| p.excluded_models.is_empty())
        {
            return Ok(());
        }
        let body = collect_response_bytes(
            self.response.take(),
            self.buffered_body.take(),
            std::mem::take(&mut self.prefetched_body),
        )
        .await?;
        let body = crate::content_encoding::decode_request_body(
            &mut self.headers,
            body,
            MAX_BUFFERED_SUCCESS_RESPONSE_BYTES,
        )
        .map_err(|e| e.to_string())?;
        let mut value: Value =
            serde_json::from_slice(&body).map_err(|_| "上游模型目录格式无效".to_string())?;
        if cache_account_catalog {
            crate::account_models::cache(api_service, provider, &value)?;
        }
        for field in ["data", "models"] {
            if let Some(models) = value.get_mut(field).and_then(Value::as_array_mut) {
                models.retain(|model| {
                    if cache_plan_catalog && model["visibility"] != "list" {
                        return false;
                    }
                    let name = model
                        .get("id")
                        .or_else(|| model.get("slug"))
                        .and_then(Value::as_str);
                    name.is_some_and(|name| {
                        codex_companion_core::account_policy_block_reason(
                            policy,
                            provider,
                            Some(name),
                            chrono::Utc::now(),
                        ) != Some("account_model_excluded")
                    })
                });
            }
        }
        if codex_catalog {
            crate::model_catalog::adapt_codex_model_catalog(&mut value);
            if let Some(models) = value.get_mut("models").and_then(Value::as_array_mut) {
                for entry in models {
                    if provider.kind != ProviderKind::OfficialCodex {
                        entry["use_responses_lite"] = json!(false);
                    }
                    let Some(model) = entry["slug"].as_str() else {
                        continue;
                    };
                    if let Some(preferences) = codex_companion_core::load_model_preferences(
                        api_service.config_store(),
                        &provider.id,
                        model,
                    )
                    .map_err(|e| e.to_string())?
                    {
                        let native = entry.clone();
                        codex_companion_core::apply_codex_model_preferences(
                            entry,
                            &preferences,
                            !provider_endpoint_is_chat_completions(&provider.base_url),
                            Some(&native),
                        );
                    }
                }
            }
        }
        self.buffered_body = Some(Bytes::from(value.to_string()));
        self.headers.remove(header::CONTENT_LENGTH);
        self.headers.remove(header::CONTENT_ENCODING);
        Ok(())
    }
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn merge_model_catalogs(&mut self, catalogs: Vec<Value>) {
        let Some(body) = &self.buffered_body else {
            return;
        };
        let Ok(mut primary) = serde_json::from_slice::<Value>(body) else {
            return;
        };
        crate::model_catalog::merge_codex_catalogs(&mut primary, catalogs);
        self.buffered_body = Some(Bytes::from(primary.to_string()));
        self.headers.remove(header::ETAG);
        self.headers.remove(header::LAST_MODIFIED);
        self.headers.remove(header::CONTENT_LENGTH);
    }

    pub(crate) fn buffered_catalog(&self) -> Option<Value> {
        serde_json::from_slice(self.buffered_body.as_deref()?).ok()
    }

    pub(crate) fn retry_after_seconds(&self) -> Option<u64> {
        self.headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                codex_companion_health::retry_after_seconds(value, chrono::Utc::now())
            })
    }

    pub(crate) fn oauth_refresh_error(&self) -> Option<&str> {
        self.oauth_refresh_error.as_deref()
    }

    pub(crate) fn oauth_refresh_failure(&self) -> Option<&FailureClassification> {
        self.oauth_refresh_failure.as_ref()
    }

    pub(crate) async fn text(mut self) -> Result<String, String> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.prefetched_body.pop_front() {
            if append_limited_error_response_chunk(&mut bytes, &chunk) {
                return Ok(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        if let Some(body) = self.buffered_body.take() {
            append_limited_error_response_chunk(&mut bytes, &body);
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        let response = self
            .response
            .take()
            .ok_or_else(|| "upstream response body is unavailable".to_string())?;
        append_limited_error_response_body(response, &mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(crate) fn validate_plan_terminal(&self) -> Result<(), StreamPreflightError> {
        let buffered;
        let bytes = if let Some(body) = &self.buffered_body {
            body.as_ref()
        } else {
            buffered = self
                .prefetched_body
                .iter()
                .flat_map(|chunk| chunk.iter().copied())
                .collect::<Vec<_>>();
            &buffered
        };
        for line in bytes.split(|b| *b == b'\n') {
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            if let Ok(value) = serde_json::from_slice::<Value>(data) {
                if matches!(
                    value["type"].as_str(),
                    Some("response.done" | "response.incomplete")
                ) {
                    return Err(StreamPreflightError::Protocol(
                        "ChatGPT 套餐缺少 response.completed 完成事件".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn observe_quota(
        &self,
        store: &codex_companion_core::ConfigStore,
        provider: &ProviderConfig,
    ) {
        if let Some(value) =
            codex_companion_core::quota_observation::QuotaObservation::from_headers(&self.headers)
        {
            let _ = codex_companion_core::quota_observation::record_observation(
                store, provider, &value,
            );
        }
    }

    pub(crate) fn public_error_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for key in [
            "content-type",
            "x-request-id",
            "openai-request-id",
            "retry-after",
        ] {
            if let Some(value) = self.headers.get(key) {
                headers.insert(key, value.clone());
            }
        }
        headers
    }

    pub(crate) async fn preflight_stream_failure(
        &mut self,
        has_fallback_candidate: bool,
    ) -> Result<(), StreamPreflightError> {
        if let Some(result) = self.cached_preflight.take() {
            return result;
        }
        self.preflight_stream_failure_with_hold(has_fallback_candidate, STREAM_PREFLIGHT_MAX_HOLD)
            .await
    }

    /// Inspect only the uncommitted response. Preserve both body and preflight
    /// result so ordinary routing consumes them once if recovery is inapplicable.
    pub(crate) async fn history_recovery_body(
        &mut self,
        body: &[u8],
        fallback: bool,
    ) -> Option<Bytes> {
        let error = if self.status.is_success() {
            let result = self.preflight_stream_failure(fallback).await;
            let message = match &result {
                Err(StreamPreflightError::Semantic(message)) => Some(message.clone()),
                _ => None,
            };
            self.cached_preflight = Some(result);
            message?
        } else if matches!(self.status.as_u16(), 400 | 422 | 502) {
            if self.buffered_body.is_none() {
                let mut bytes = Vec::new();
                let response = self.response.take()?;
                if tokio::time::timeout(
                    Duration::from_secs(15),
                    append_limited_error_response_body(response, &mut bytes),
                )
                .await
                .is_err()
                {
                    bytes = b"upstream error body timed out".to_vec();
                }
                self.buffered_body = Some(Bytes::from(bytes));
            }
            String::from_utf8_lossy(self.buffered_body.as_deref()?).into_owned()
        } else {
            return None;
        };
        crate::public_responses::recover_history(body, &error)
    }

    async fn preflight_stream_failure_with_hold(
        &mut self,
        has_fallback_candidate: bool,
        max_hold: Duration,
    ) -> Result<(), StreamPreflightError> {
        if !self.status.is_success() {
            return Ok(());
        }
        if let Some(body) = self
            .buffered_body
            .as_deref()
            .filter(|body| looks_like_sse(body))
        {
            return preflight_buffered_sse(body, has_fallback_candidate);
        }
        if !is_event_stream(&self.headers) || self.response.is_none() {
            return Ok(());
        }
        let mut inspection = Vec::new();
        let mut prefetched_bytes = 0_usize;
        let started_at = Instant::now();
        let flush_at = (self.transform == ResponseTransform::None).then_some(started_at + max_hold);
        loop {
            let next_chunk = self
                .response
                .as_mut()
                .expect("response checked above")
                .chunk();
            let next_chunk = wait_for_preflight_chunk(next_chunk, started_at);
            let chunk = if let Some(flush_at) = flush_at {
                match tokio::time::timeout_at(flush_at, next_chunk).await {
                    Ok(chunk) => chunk?,
                    // Once committed, later failures are reported as SSE failures,
                    // not silently retried against another billable upstream.
                    Err(_) => return Ok(()),
                }
            } else {
                next_chunk.await?
            }
            .map_err(|error| {
                StreamPreflightError::Network(format!("读取上游 SSE 首帧失败: {error}"))
            })?;
            let Some(chunk) = chunk else {
                match preflight_sse_blocks(&mut inspection, has_fallback_candidate, false, true)? {
                    StreamPreflightProgress::Ready => return Ok(()),
                    StreamPreflightProgress::FrameTooLarge => {
                        inspection.clear();
                        return self.resolve_oversized_sse_frame(has_fallback_candidate);
                    }
                    StreamPreflightProgress::Continue => {}
                }
                if !inspection.is_empty() && !could_start_sse_frame(&inspection) {
                    match inspect_non_sse_body(&inspection, true) {
                        NonSsePreflight::SemanticFailure(message) => {
                            return Err(StreamPreflightError::Semantic(message));
                        }
                        NonSsePreflight::PendingJson | NonSsePreflight::Opaque => {
                            inspection.clear();
                            return self.resolve_opaque_event_stream(has_fallback_candidate);
                        }
                    }
                }
                return Err(StreamPreflightError::Protocol(
                    "上游 SSE 在输出内容前结束".to_string(),
                ));
            };
            let remaining_preflight_bytes =
                MAX_STREAM_PREFLIGHT_BYTES.saturating_sub(prefetched_bytes);
            prefetched_bytes = prefetched_bytes.saturating_add(chunk.len());
            let inspected_chunk_bytes = remaining_preflight_bytes.min(chunk.len());
            let mut inspected_chunk = &chunk[..inspected_chunk_bytes];
            self.prefetched_body.push_back(chunk.clone());
            while !inspected_chunk.is_empty() {
                let remaining_frame_bytes = MAX_SSE_FRAME_BYTES.saturating_sub(inspection.len());
                if remaining_frame_bytes == 0 {
                    inspection.clear();
                    return self.resolve_oversized_sse_frame(has_fallback_candidate);
                }
                let take = remaining_frame_bytes.min(inspected_chunk.len());
                inspection.extend_from_slice(&inspected_chunk[..take]);
                inspected_chunk = &inspected_chunk[take..];
                match preflight_sse_blocks(&mut inspection, has_fallback_candidate, false, false)? {
                    StreamPreflightProgress::Ready => return Ok(()),
                    StreamPreflightProgress::FrameTooLarge => {
                        inspection.clear();
                        return self.resolve_oversized_sse_frame(has_fallback_candidate);
                    }
                    StreamPreflightProgress::Continue => {}
                }
                if !inspection.is_empty() && !could_start_sse_frame(&inspection) {
                    match inspect_non_sse_body(&inspection, false) {
                        NonSsePreflight::PendingJson => {}
                        NonSsePreflight::SemanticFailure(message) => {
                            return Err(StreamPreflightError::Semantic(message));
                        }
                        NonSsePreflight::Opaque => {
                            inspection.clear();
                            return self.resolve_opaque_event_stream(has_fallback_candidate);
                        }
                    }
                }
                if sse_frame_limit_reached(inspection.len(), MAX_SSE_FRAME_BYTES) {
                    inspection.clear();
                    return self.resolve_oversized_sse_frame(has_fallback_candidate);
                }
            }
            if prefetched_bytes >= MAX_STREAM_PREFLIGHT_BYTES {
                // The total preflight budget can be exhausted by many valid small frames.
                // The current unfinished frame is bounded independently above.
                return Ok(());
            }
        }
    }

    fn resolve_opaque_event_stream(
        &mut self,
        has_fallback_candidate: bool,
    ) -> Result<(), StreamPreflightError> {
        if has_fallback_candidate || self.transform != ResponseTransform::None {
            return Err(StreamPreflightError::Protocol(
                "上游声明了 SSE，但响应不使用可识别的 SSE 帧格式".to_string(),
            ));
        }
        self.opaque_event_stream = true;
        Ok(())
    }

    fn resolve_oversized_sse_frame(
        &mut self,
        has_fallback_candidate: bool,
    ) -> Result<(), StreamPreflightError> {
        let message = format!(
            "上游 SSE 单帧达到 {} MiB 本地检查上限",
            MAX_SSE_FRAME_BYTES / (1024 * 1024)
        );
        if has_fallback_candidate {
            return Err(StreamPreflightError::Protocol(message));
        }
        match self.transform {
            ResponseTransform::None => {
                self.opaque_event_stream = true;
                Ok(())
            }
            ResponseTransform::ChatCompletionsToResponses => Ok(()),
            ResponseTransform::OfficialCodexStreamToResponse => {
                Err(StreamPreflightError::Protocol(message))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UpstreamRequestError {
    message: String,
    failure: Option<FailureClassification>,
    retry_after_seconds: Option<u64>,
}

impl UpstreamRequestError {
    fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            failure: None,
            retry_after_seconds: None,
        }
    }

    fn oauth(error: CodexOAuthError) -> Self {
        let failure = error.failure_classification();
        Self {
            message: error.message,
            failure: Some(failure),
            retry_after_seconds: error.retry_after_seconds,
        }
    }

    fn upstream(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            failure: Some(classify_failure(
                Some(StatusCode::BAD_GATEWAY.as_u16()),
                &message,
            )),
            message,
            retry_after_seconds: None,
        }
    }

    pub(crate) fn message_text(&self) -> &str {
        &self.message
    }

    pub(crate) fn failure(&self) -> Option<&FailureClassification> {
        self.failure.as_ref()
    }

    pub(crate) fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }
}

impl From<String> for UpstreamRequestError {
    fn from(message: String) -> Self {
        Self::message(message)
    }
}

impl fmt::Display for UpstreamRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for UpstreamRequestError {}

async fn wait_for_preflight_chunk<T>(
    next_chunk: impl std::future::Future<Output = T>,
    started_at: Instant,
) -> Result<T, StreamPreflightError> {
    let _ = started_at;
    tokio::time::timeout(STREAM_PREFLIGHT_IDLE_TIMEOUT, next_chunk)
        .await
        .map_err(|_| {
            StreamPreflightError::Network(format!(
                "本地等待上游 SSE 事件超时（连续等待 {} 秒）；上游是否完成尚未确认",
                STREAM_PREFLIGHT_IDLE_TIMEOUT.as_secs()
            ))
        })
}

fn preflight_buffered_sse(
    body: &[u8],
    hold_reasoning_for_fallback: bool,
) -> Result<(), StreamPreflightError> {
    let mut inspection = body.to_vec();
    match preflight_sse_blocks(
        &mut inspection,
        hold_reasoning_for_fallback,
        hold_reasoning_for_fallback,
        true,
    )? {
        StreamPreflightProgress::Ready => Ok(()),
        StreamPreflightProgress::Continue => Err(StreamPreflightError::Protocol(
            "上游 SSE 在输出内容前结束".to_string(),
        )),
        StreamPreflightProgress::FrameTooLarge => Err(StreamPreflightError::Protocol(format!(
            "上游 SSE 单帧达到 {} MiB 本地检查上限",
            MAX_SSE_FRAME_BYTES / (1024 * 1024)
        ))),
    }
}

fn preflight_sse_blocks(
    inspection: &mut Vec<u8>,
    hold_reasoning_for_fallback: bool,
    hold_output_for_fallback: bool,
    end_of_stream: bool,
) -> Result<StreamPreflightProgress, StreamPreflightError> {
    while let Some(boundary) = next_sse_block_boundary(inspection, end_of_stream) {
        if sse_frame_limit_reached(boundary.block_end, MAX_SSE_FRAME_BYTES) {
            return Ok(StreamPreflightProgress::FrameTooLarge);
        }
        let block = String::from_utf8_lossy(&inspection[..boundary.block_end]).into_owned();
        inspection.drain(..boundary.drain_len);
        match preflight_sse_block(&block) {
            StreamPreflight::Continue => {}
            StreamPreflight::Reasoning if hold_reasoning_for_fallback => {}
            StreamPreflight::Progress if hold_output_for_fallback => {}
            StreamPreflight::OutputStarted if hold_output_for_fallback => {}
            StreamPreflight::Reasoning
            | StreamPreflight::Progress
            | StreamPreflight::OutputStarted => {
                return Ok(StreamPreflightProgress::Ready);
            }
            StreamPreflight::Terminal => return Ok(StreamPreflightProgress::Ready),
            StreamPreflight::Failure(message) => {
                return Err(StreamPreflightError::Semantic(message));
            }
        }
    }
    Ok(StreamPreflightProgress::Continue)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamPreflightProgress {
    Continue,
    Ready,
    FrameTooLarge,
}

enum NonSsePreflight {
    PendingJson,
    Opaque,
    SemanticFailure(String),
}

fn inspect_non_sse_body(body: &[u8], end_of_stream: bool) -> NonSsePreflight {
    let start = body
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(body.len());
    let trimmed = &body[start..];
    let starts_json = matches!(trimmed.first(), Some(b'{') | Some(b'['));
    match serde_json::from_slice::<Value>(trimmed) {
        Ok(value) => semantic_failure_message(&value)
            .map(NonSsePreflight::SemanticFailure)
            .unwrap_or(NonSsePreflight::Opaque),
        Err(error) if starts_json && error.is_eof() && !end_of_stream => {
            NonSsePreflight::PendingJson
        }
        Err(_) => NonSsePreflight::Opaque,
    }
}

enum StreamPreflight {
    Continue,
    Reasoning,
    Progress,
    OutputStarted,
    Terminal,
    Failure(String),
}

fn preflight_sse_block(block: &str) -> StreamPreflight {
    let data = block
        .split(['\r', '\n'])
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return StreamPreflight::Continue;
    }
    if data == "[DONE]" {
        // [DONE] 不是 Responses API 的完成响应，不能单独据此提交响应。
        // Chat Completions 的真实终止块会带 finish_reason；直通 Responses
        // 则必须带 response.completed 或 response.incomplete。
        return StreamPreflight::Continue;
    }
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return StreamPreflight::Continue;
    };
    if let Some(message) = semantic_failure_message(&value) {
        return StreamPreflight::Failure(message);
    }
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if matches!(event_type, "response.completed" | "response.incomplete") {
        return StreamPreflight::Terminal;
    }
    if matches!(
        event_type,
        "response.compaction.compacting" | "response.compaction.completed"
    ) || (matches!(
        event_type,
        "response.output_item.added" | "response.output_item.done"
    ) && value.pointer("/item/type").and_then(Value::as_str) == Some("compaction"))
    {
        return StreamPreflight::Progress;
    }
    if value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.is_empty())
    {
        return StreamPreflight::Terminal;
    }
    let reasoning_event = event_type.contains("reasoning")
        || value
            .pointer("/item/type")
            .and_then(Value::as_str)
            .is_some_and(|item_type| item_type == "reasoning");
    if reasoning_event {
        // An empty reasoning item is metadata, not a reason to commit HTTP 200.
        return if value.get("delta").is_some_and(nonempty_json_value)
            || value.get("text").is_some_and(nonempty_json_value)
        {
            StreamPreflight::Reasoning
        } else {
            StreamPreflight::Continue
        };
    }
    if has_visible_stream_output(&value, event_type) {
        return StreamPreflight::OutputStarted;
    }
    StreamPreflight::Continue
}

pub(crate) fn response_event_has_visible_output(value: &Value) -> bool {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    has_visible_stream_output(value, event_type)
}

fn has_visible_stream_output(value: &Value, event_type: &str) -> bool {
    if value
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str)
        .is_some_and(|content| !content.is_empty())
        || value
            .pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
        || value
            .pointer("/choices/0/message")
            .is_some_and(message_has_visible_output)
    {
        return true;
    }

    if matches!(
        event_type,
        "response.output_item.added" | "response.output_item.done"
    ) {
        return value
            .get("item")
            .is_some_and(response_item_has_visible_output);
    }
    if event_type == "response.content_part.added" {
        return value
            .get("part")
            .is_some_and(content_part_has_visible_output);
    }
    if event_type.contains("function_call") || event_type.contains("custom_tool") {
        return value.get("delta").is_some_and(nonempty_json_value)
            || value
                .get("item")
                .is_some_and(response_item_has_visible_output);
    }
    event_type == "response.output_text.delta"
        && value
            .get("delta")
            .and_then(Value::as_str)
            .is_some_and(|delta| !delta.is_empty())
}

fn response_item_has_visible_output(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => false,
        Some("function_call" | "custom_tool_call" | "tool_search_call") => true,
        Some("message") => item
            .get("content")
            .is_some_and(content_part_has_visible_output),
        _ => {
            item.get("content")
                .is_some_and(content_part_has_visible_output)
                || item.get("arguments").is_some_and(nonempty_json_value)
        }
    }
}

fn message_has_visible_output(message: &Value) -> bool {
    message
        .get("content")
        .is_some_and(content_part_has_visible_output)
        || message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
}

fn content_part_has_visible_output(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.is_empty(),
        Value::Array(parts) => parts.iter().any(content_part_has_visible_output),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("reasoning") {
                return false;
            }
            ["text", "output_text", "content", "arguments"]
                .into_iter()
                .filter_map(|key| object.get(key))
                .any(nonempty_json_value)
        }
        _ => false,
    }
}

fn nonempty_json_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseTransform {
    None,
    ChatCompletionsToResponses,
    OfficialCodexStreamToResponse,
}

pub(crate) struct UpstreamRequest<'a> {
    provider: &'a ProviderConfig,
    method: &'a Method,
    uri: &'a Uri,
    headers: &'a HeaderMap,
    body: Bytes,
    upstream: &'a str,
    map_session_ids: bool,
}

impl<'a> UpstreamRequest<'a> {
    pub(crate) fn new(
        provider: &'a ProviderConfig,
        method: &'a Method,
        uri: &'a Uri,
        headers: &'a HeaderMap,
        body: Bytes,
        upstream: &'a str,
    ) -> Self {
        Self {
            provider,
            method,
            uri,
            headers,
            body,
            upstream,
            map_session_ids: true,
        }
    }
    pub(crate) fn with_session_mapping(mut self, enabled: bool) -> Self {
        self.map_session_ids = enabled;
        self
    }
}

#[derive(Clone, Copy)]
struct UpstreamRequestHeaders<'a> {
    official_codex: bool,
    azure_api_key: bool,
    authorization: Option<&'a str>,
    chatgpt_account_id: Option<&'a str>,
    session_identity: Option<&'a str>,
}

fn inline_compaction_body(
    provider: &ProviderConfig,
    method: &Method,
    uri: &Uri,
    upstream: &str,
    body: &Bytes,
) -> Result<Option<(Uri, String, Bytes)>, UpstreamRequestError> {
    if provider.kind != ProviderKind::OfficialCodex
        || method != Method::POST
        || uri.path().trim_end_matches('/') != "/v1/responses/compact"
        || codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
    {
        return Ok(None);
    }
    // Custom endpoints retain their own standalone compact protocol.
    let Ok(mut url) = reqwest::Url::parse(upstream) else {
        return Ok(None);
    };
    if url.host_str() != Some("chatgpt.com") || url.path() != "/backend-api/codex/responses/compact"
    {
        return Ok(None);
    }
    let mut value: Value =
        serde_json::from_slice(body).map_err(|_| "压缩请求 JSON 无效".to_string())?;
    let items = value
        .get_mut("input")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| "压缩请求必须包含完整 input 数组".to_string())?;
    items.retain(|item| item["type"] != "compaction_trigger");
    items.push(json!({"type":"compaction_trigger"}));
    value["stream"] = json!(false); // The existing non-stream bridge collects SSE.
    url.set_path("/backend-api/codex/responses");
    let rewritten = match uri.query() {
        Some(query) => format!("/v1/responses?{query}"),
        None => "/v1/responses".into(),
    }
    .parse()
    .map_err(|_| "压缩 URI 无效".to_string())?;
    Ok(Some((
        rewritten,
        url.to_string(),
        Bytes::from(value.to_string()),
    )))
}

fn adapt_inline_compaction(value: &mut Value) -> Result<(), String> {
    if value["status"] != "completed"
        || !value["output"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["type"] == "compaction"
                    && item["encrypted_content"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
            })
        })
    {
        return Err("上游未返回已完成的压缩记录，未将普通生成当作压缩成功".into());
    }
    value["object"] = json!("response.compaction");
    Ok(())
}

pub(crate) async fn send_upstream(
    client: &reqwest::Client,
    api_service: &ApiServiceStore,
    request: UpstreamRequest<'_>,
) -> Result<UpstreamResponse, UpstreamRequestError> {
    if let Some((uri, upstream, body)) = inline_compaction_body(
        request.provider,
        request.method,
        request.uri,
        request.upstream,
        &request.body,
    )? {
        let rewritten = UpstreamRequest::new(
            request.provider,
            request.method,
            &uri,
            request.headers,
            body,
            &upstream,
        )
        .with_session_mapping(request.map_session_ids);
        let mut response = send_upstream_raw(client, api_service, rewritten).await?;
        response.inline_compaction = true;
        Ok(response)
    } else {
        send_upstream_raw(client, api_service, request).await
    }
}

async fn send_upstream_raw(
    client: &reqwest::Client,
    api_service: &ApiServiceStore,
    request: UpstreamRequest<'_>,
) -> std::result::Result<UpstreamResponse, UpstreamRequestError> {
    let UpstreamRequest {
        provider,
        method,
        uri,
        headers,
        body,
        upstream,
        map_session_ids,
    } = request;
    let plan_client;
    let client = if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        if !(method == Method::GET && uri.path() == "/v1/models"
            || method == Method::POST && uri.path() == "/v1/responses")
        {
            return Err("ChatGPT 套餐仅支持公共模型目录与 Responses 生成接口"
                .to_string()
                .into());
        }
        let expected = format!("https://api.openai.com{}", uri.path());
        if upstream != expected {
            return Err("ChatGPT 套餐不允许覆盖公共 API 地址".to_string().into());
        }
        plan_client = codex_companion_core::runtime_preferences::provider_http_client_builder(
            api_service.config_store(),
            &provider.id,
        )
        .map_err(|e| e.to_string())?
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法创建 ChatGPT 套餐请求客户端".to_string())?;
        &plan_client
    } else {
        client
    };
    let mut mapped_headers = headers.clone();
    let body = if method == Method::POST && is_responses_generation_url(uri.path()) {
        if let Ok(mut value) = serde_json::from_slice::<Value>(&body) {
            crate::model_preferences::apply(
                api_service.config_store(),
                provider,
                &mut mapped_headers,
                &mut value,
                false,
            )?;
            Bytes::from(value.to_string())
        } else {
            body
        }
    } else {
        body
    };

    crate::session_identity::headers(provider, &mut mapped_headers, map_session_ids);
    let headers = &mapped_headers;
    let body = if method == Method::POST && map_session_ids {
        if let Ok(mut value) = serde_json::from_slice::<Value>(&body) {
            crate::session_identity::body(provider, &mut value, true);
            Bytes::from(value.to_string())
        } else {
            body
        }
    } else {
        body
    };
    let mut catalog_headers;
    let headers = if method == Method::GET && uri.path() == "/v1/models" {
        // Local catalog repairs change the payload independently of the
        // upstream ETag, so revalidate by fetching the full source catalog.
        catalog_headers = headers.clone();
        catalog_headers.remove(header::IF_NONE_MATCH);
        catalog_headers.remove(header::IF_MODIFIED_SINCE);
        &catalog_headers
    } else {
        headers
    };
    let reqwest_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|error| format!("invalid method: {error}"))?;
    let transform = match response_transform(provider, method, uri) {
        ResponseTransform::None
            if official_codex_needs_non_stream_bridge(provider, method, uri, &body) =>
        {
            ResponseTransform::OfficialCodexStreamToResponse
        }
        transform => transform,
    };
    let upstream = if transform == ResponseTransform::ChatCompletionsToResponses {
        chat_completions_url(provider, upstream)
    } else {
        upstream.to_string()
    };
    let mut authorization = None;
    let mut agent_identity_task_id = None;
    let mut official_oauth = false;
    let mut chatgpt_account_id = None;
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        authorization = Some(format!(
            "Bearer {}",
            codex_companion_provider::chatgpt_plan::ensure_plan_access_with_client(
                provider, client
            )
            .await?
        ));
    } else if provider.kind == ProviderKind::OfficialCodex {
        chatgpt_account_id = provider
            .account
            .as_ref()
            .and_then(|account| account.account_id.clone())
            .filter(|account_id| !account_id.trim().is_empty());
        if provider_uses_agent_identity(provider) {
            let auth = ensure_agent_identity_authorization(client, provider, None)
                .await
                .map_err(|error| error.to_string())?;
            agent_identity_task_id = Some(auth.task_id);
            authorization = Some(auth.header);
        } else if provider_uses_codex_oauth(provider) {
            official_oauth = true;
            let (auth, _) =
                ensure_codex_auth_snapshot_with_status_detailed_with_client(provider, client)
                    .await
                    .map_err(UpstreamRequestError::oauth)?;
            chatgpt_account_id = auth.account_id.or(chatgpt_account_id);
            authorization = Some(format!("Bearer {}", auth.access_token));
        } else {
            authorization = resolve_auth_token(provider).map(|token| format!("Bearer {token}"));
        }
    } else if let Some(token) = resolve_auth_token(provider) {
        authorization = Some(format!("Bearer {token}"));
    }
    let mut tool_identity = ToolIdentity::from_request(&body);
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        tool_identity.enable_plan_search(&body);
    }
    let mut lite_headers = headers.clone();
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        for key in [
            "chatgpt-account-id",
            "openai-organization",
            "openai-project",
        ] {
            lite_headers.remove(key);
        }
    }
    let session_identity = official_codex_session_identity(provider, method, uri, headers, &body);
    let body = normalize_official_responses_input(
        provider,
        method,
        uri,
        body,
        session_identity.as_deref(),
    );
    let body = if method == Method::POST && is_responses_generation_url(uri.path()) {
        if let Ok(mut value) = serde_json::from_slice::<Value>(&body) {
            if provider.kind != ProviderKind::OfficialCodex {
                crate::public_responses::normalize(&mut value);
            }
            crate::responses_lite::normalize(
                &mut lite_headers,
                &mut value,
                provider.kind == ProviderKind::OfficialCodex,
                false,
            );
            Bytes::from(value.to_string())
        } else {
            body
        }
    } else {
        body
    };
    let body = if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider)
        && method == Method::POST
    {
        if !is_responses_generation_url(uri.path()) {
            return Err("ChatGPT 套餐仅支持 Responses 生成接口".to_string().into());
        }
        let mut value: Value =
            serde_json::from_slice(&body).map_err(|_| "ChatGPT 套餐请求 JSON 无效".to_string())?;
        crate::plan_request::normalize(&mut value, false)?;
        for key in [
            "chatgpt-account-id",
            "openai-organization",
            "openai-project",
            "x-openai-internal-codex-responses-lite",
        ] {
            lite_headers.remove(key);
        }
        Bytes::from(value.to_string())
    } else {
        body
    };
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        let internal = lite_headers
            .keys()
            .filter(|key| {
                matches!(
                    key.as_str(),
                    "originator"
                        | "openai-beta"
                        | "version"
                        | "chatgpt-account-id"
                        | "openai-organization"
                        | "openai-project"
                ) || key.as_str().starts_with("x-codex-")
                    || key.as_str().starts_with("x-openai-internal-")
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in internal {
            lite_headers.remove(key);
        }
        lite_headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static("CodexCompanion"),
        );
    }
    let headers = &lite_headers;
    let body = rewrite_model(provider, body);
    let (body, tool_context, chat_messages) =
        if transform == ResponseTransform::ChatCompletionsToResponses {
            responses_body_to_chat_completions_with_store(
                body,
                &provider.id,
                provider_supports_chat_prompt_cache_key(provider),
                Some(api_service),
            )
        } else {
            (body, ChatToolContext::default(), Vec::new())
        };
    let body = if transform == ResponseTransform::ChatCompletionsToResponses {
        if let Ok(mut value) = serde_json::from_slice::<Value>(&body) {
            if let Some(model) = value["model"].as_str() {
                if let Some(preferences) = codex_companion_core::load_model_preferences(
                    api_service.config_store(),
                    &provider.id,
                    model,
                )
                .map_err(|e| e.to_string())?
                {
                    codex_companion_core::apply_codex_chat_reasoning_field(
                        &mut value,
                        &preferences,
                    );
                }
            }
            Bytes::from(value.to_string())
        } else {
            body
        }
    } else {
        body
    };
    let mut response = build_upstream_request(
        client,
        &reqwest_method,
        &upstream,
        headers,
        UpstreamRequestHeaders {
            official_codex: provider.kind == ProviderKind::OfficialCodex,
            azure_api_key: codex_companion_core::provider_uses_azure_api_key(provider),
            authorization: authorization.as_deref(),
            chatgpt_account_id: chatgpt_account_id.as_deref(),
            session_identity: session_identity.as_deref(),
        },
    )
    .body(body.clone())
    .send()
    .await
    .map_err(|error| format_upstream_request_error(&error, &upstream))?;
    let mut buffered_error = None;
    if agent_identity_task_id.is_some() && response.status() == reqwest::StatusCode::UNAUTHORIZED {
        let task_id = agent_identity_task_id
            .as_deref()
            .expect("agent identity task checked above");
        let status = response.status();
        let response_headers = response.headers().clone();
        let error_body = read_auth_error_response_body(response, "Agent Identity").await?;
        let error_text = String::from_utf8_lossy(&error_body).into_owned();
        if is_agent_identity_task_invalid(status, &error_text) {
            let auth = ensure_agent_identity_authorization(client, provider, Some(task_id))
                .await
                .map_err(|error| error.to_string())?;
            response = build_upstream_request(
                client,
                &reqwest_method,
                &upstream,
                headers,
                UpstreamRequestHeaders {
                    official_codex: true,
                    azure_api_key: false,
                    authorization: Some(&auth.header),
                    chatgpt_account_id: chatgpt_account_id.as_deref(),
                    session_identity: session_identity.as_deref(),
                },
            )
            .body(body.clone())
            .send()
            .await
            .map_err(|error| format_upstream_request_error(&error, &upstream))?;
        } else {
            let redacted = redact_agent_identity_body(provider, &error_text);
            buffered_error = Some(Bytes::from(redacted));
            return Ok(UpstreamResponse {
                response: None,
                buffered_body: buffered_error,
                prefetched_body: VecDeque::new(),
                opaque_event_stream: false,
                cached_preflight: None,
                inline_compaction: false,
                status,
                headers: response_headers,
                oauth_refresh_error: None,
                oauth_refresh_failure: None,
                transform,
                tool_context,
                tool_identity,
                chat_messages,
            });
        }
    }
    if official_oauth && response.status() == reqwest::StatusCode::UNAUTHORIZED {
        let status = response.status();
        let mut response_headers = response.headers().clone();
        let failed_access_token = authorization
            .as_deref()
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|value| !value.is_empty());

        if let Some(failed_access_token) = failed_access_token {
            match refresh_codex_auth_snapshot_after_unauthorized_detailed_with_client(
                provider,
                failed_access_token,
                client,
            )
            .await
            {
                Ok(auth) => {
                    chatgpt_account_id = auth.account_id.or(chatgpt_account_id);
                    authorization = Some(format!("Bearer {}", auth.access_token));
                    drop(response);
                    response = build_upstream_request(
                        client,
                        &reqwest_method,
                        &upstream,
                        headers,
                        UpstreamRequestHeaders {
                            official_codex: true,
                            azure_api_key: false,
                            authorization: authorization.as_deref(),
                            chatgpt_account_id: chatgpt_account_id.as_deref(),
                            session_identity: session_identity.as_deref(),
                        },
                    )
                    .body(body.clone())
                    .send()
                    .await
                    .map_err(|error| format_upstream_request_error(&error, &upstream))?;
                }
                Err(refresh_error) => {
                    if let Some(seconds) = refresh_error.retry_after_seconds {
                        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                            response_headers.insert(header::RETRY_AFTER, value);
                        }
                    }
                    let refresh_failure = refresh_error.failure_classification();
                    let error_body = read_auth_error_response_body(response, "官方 OAuth").await?;
                    return Ok(UpstreamResponse {
                        response: None,
                        buffered_body: Some(error_body),
                        prefetched_body: VecDeque::new(),
                        opaque_event_stream: false,
                        cached_preflight: None,
                        inline_compaction: false,
                        status,
                        headers: response_headers,
                        oauth_refresh_error: Some(format!(
                            "官方 OAuth 401 后刷新失败: {refresh_error}"
                        )),
                        oauth_refresh_failure: Some(refresh_failure),
                        transform,
                        tool_context,
                        tool_identity,
                        chat_messages,
                    });
                }
            }
        } else {
            let error_body = read_auth_error_response_body(response, "官方 OAuth").await?;
            return Ok(UpstreamResponse {
                response: None,
                buffered_body: Some(error_body),
                prefetched_body: VecDeque::new(),
                opaque_event_stream: false,
                cached_preflight: None,
                inline_compaction: false,
                status,
                headers: response_headers,
                oauth_refresh_error: None,
                oauth_refresh_failure: None,
                transform,
                tool_context,
                tool_identity,
                chat_messages,
            });
        }
    }
    let status = response.status();
    let mut headers = response.headers().clone();
    let inspect_body = status.is_success()
        && method == Method::POST
        && uri
            .path_and_query()
            .is_some_and(|value| is_responses_generation_url(value.as_str()))
        && !is_event_stream(&headers);
    let (response, buffered_body) = if inspect_body {
        let body = read_limited_success_response_body(response).await?;
        validate_successful_responses_body(transform, &body)?;
        let restored = tool_identity.restore_json(body.clone());
        if restored != body {
            headers.remove(header::CONTENT_LENGTH);
            headers.remove(header::ETAG);
        }
        (None, Some(restored))
    } else {
        (Some(response), buffered_error)
    };
    Ok(UpstreamResponse {
        response,
        buffered_body,
        prefetched_body: VecDeque::new(),
        opaque_event_stream: false,
        cached_preflight: None,
        inline_compaction: false,
        status,
        headers,
        oauth_refresh_error: None,
        oauth_refresh_failure: None,
        transform,
        tool_context,
        tool_identity,
        chat_messages,
    })
}

async fn read_auth_error_response_body(
    response: reqwest::Response,
    credential_kind: &str,
) -> std::result::Result<Bytes, UpstreamRequestError> {
    let mut body = Vec::new();
    append_limited_error_response_body(response, &mut body)
        .await
        .map_err(|error| {
            UpstreamRequestError::message(format!("读取 {credential_kind} 失败响应失败: {error}"))
        })?;
    Ok(Bytes::from(body))
}

async fn read_limited_success_response_body(
    response: reqwest::Response,
) -> std::result::Result<Bytes, UpstreamRequestError> {
    read_limited_success_response_body_with_limit(response, MAX_BUFFERED_SUCCESS_RESPONSE_BYTES)
        .await
}

async fn read_limited_success_response_body_with_limit(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<Bytes, UpstreamRequestError> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(UpstreamRequestError::upstream(
            success_response_too_large_message(max_bytes),
        ));
    }
    let mut body = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(max_bytes as u64) as usize,
    );
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| UpstreamRequestError::message(format!("读取上游成功响应失败: {error}")))?
    {
        append_limited_success_response_chunk_with_limit(&mut body, &chunk, max_bytes)
            .map_err(UpstreamRequestError::upstream)?;
    }
    Ok(Bytes::from(body))
}

fn append_limited_success_response_chunk(body: &mut Vec<u8>, chunk: &[u8]) -> Result<(), String> {
    append_limited_success_response_chunk_with_limit(
        body,
        chunk,
        MAX_BUFFERED_SUCCESS_RESPONSE_BYTES,
    )
}

fn append_limited_success_response_chunk_with_limit(
    body: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> Result<(), String> {
    if body.len().saturating_add(chunk.len()) > max_bytes {
        return Err(success_response_too_large_message(max_bytes));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

fn success_response_too_large_message(max_bytes: usize) -> String {
    format!(
        "上游成功响应超过 {} 本地缓冲上限",
        display_byte_limit(max_bytes)
    )
}

fn display_byte_limit(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;

    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        return format!("{} MiB", bytes / MIB);
    }
    if bytes >= KIB && bytes.is_multiple_of(KIB) {
        return format!("{} KiB", bytes / KIB);
    }
    format!("{bytes} 字节")
}

/// Appends an upstream error response without allowing a misbehaving server to
/// make local error reporting allocate an unbounded body. The caller owns any
/// already-buffered prefix so the same limit also covers prefetched data.
async fn append_limited_error_response_body(
    mut response: reqwest::Response,
    body: &mut Vec<u8>,
) -> std::result::Result<(), reqwest::Error> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_UPSTREAM_ERROR_RESPONSE_BYTES as u64)
    {
        append_omitted_error_response_marker(body);
        return Ok(());
    }

    while let Some(chunk) = response.chunk().await? {
        if append_limited_error_response_chunk(body, &chunk) {
            return Ok(());
        }
    }
    Ok(())
}

fn append_limited_error_response_chunk(body: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let content_limit =
        MAX_UPSTREAM_ERROR_RESPONSE_BYTES.saturating_sub(UPSTREAM_ERROR_RESPONSE_TRUNCATED.len());
    let remaining = content_limit.saturating_sub(body.len());
    let chunk_prefix_len = remaining.min(chunk.len());
    body.extend_from_slice(&chunk[..chunk_prefix_len]);
    if chunk_prefix_len == chunk.len() {
        return false;
    }

    append_truncated_error_response_marker(body);
    true
}

fn append_truncated_error_response_marker(body: &mut Vec<u8>) {
    let content_limit =
        MAX_UPSTREAM_ERROR_RESPONSE_BYTES.saturating_sub(UPSTREAM_ERROR_RESPONSE_TRUNCATED.len());
    body.truncate(content_limit);
    if !body.ends_with(UPSTREAM_ERROR_RESPONSE_TRUNCATED) {
        body.extend_from_slice(UPSTREAM_ERROR_RESPONSE_TRUNCATED);
    }
}

fn append_omitted_error_response_marker(body: &mut Vec<u8>) {
    if body.is_empty() {
        body.extend_from_slice(UPSTREAM_ERROR_RESPONSE_OMITTED);
        return;
    }
    append_truncated_error_response_marker(body);
}

fn format_upstream_request_error(error: &reqwest::Error, upstream: &str) -> String {
    let endpoint = reqwest::Url::parse(upstream)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "上游服务".to_string());
    if error.is_timeout() {
        return format!("上游网络连接超时（{endpoint}）");
    }
    if error.is_connect() {
        return format!("上游网络连接失败（{endpoint}）");
    }
    format!("上游网络请求失败（{endpoint}）")
}

fn build_upstream_request(
    client: &reqwest::Client,
    method: &reqwest::Method,
    upstream: &str,
    headers: &HeaderMap,
    request_headers: UpstreamRequestHeaders<'_>,
) -> reqwest::RequestBuilder {
    let UpstreamRequestHeaders {
        official_codex,
        azure_api_key,
        authorization,
        chatgpt_account_id,
        session_identity,
    } = request_headers;
    let mut request = client.request(method.clone(), upstream);
    for (name, value) in headers {
        // Accept-Encoding 必须剥掉：relay 未启用响应解压，压缩响应会破坏 SSE 预检和协议转换。
        // 入站 API 密钥属于客户端，不能泄露给上游或覆盖所选账号。
        if matches!(
            *name,
            header::HOST | header::AUTHORIZATION | header::CONTENT_LENGTH | header::ACCEPT_ENCODING
        ) || matches!(name.as_str(), "x-api-key" | "api-key")
            || (!official_codex && name.as_str() == CODEX_RESPONSES_LITE_HEADER)
            || (official_codex
                && matches!(
                    name.as_str(),
                    "chatgpt-account-id" | "originator" | "version"
                ))
        {
            continue;
        }
        request = request.header(name, value);
    }
    if let Some(authorization) = authorization {
        request = if azure_api_key {
            request.header(
                "api-key",
                authorization
                    .strip_prefix("Bearer ")
                    .unwrap_or(authorization),
            )
        } else {
            request.header(header::AUTHORIZATION, authorization)
        };
    }
    if let Some(account_id) = chatgpt_account_id {
        request = request.header("ChatGPT-Account-Id", account_id);
    }
    if let Some(session_identity) = session_identity {
        request = request.header("session_id", session_identity);
    }
    if official_codex {
        let originator = incoming_codex_originator(headers).unwrap_or("codex_cli_rs");
        request = request.header("originator", originator);
        if let Some(version) =
            client_version_from_url(upstream).or_else(|| incoming_codex_client_version(headers))
        {
            request = request.header("version", version);
        }
    }
    request
}

fn incoming_codex_originator(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| matches!(*value, "codex_cli_rs" | "codex_vscode"))
        .or_else(|| {
            let user_agent = headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())?;
            if user_agent.contains("codex_vscode") {
                Some("codex_vscode")
            } else if user_agent.contains("codex_cli_rs") || user_agent.contains("codex-cli") {
                Some("codex_cli_rs")
            } else {
                None
            }
        })
}

fn incoming_codex_client_version(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("version")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| valid_codex_client_version(value))
        .or_else(|| {
            let user_agent = headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())?;
            user_agent
                .split_ascii_whitespace()
                .find_map(|part| {
                    part.strip_prefix("codex_cli_rs/")
                        .or_else(|| part.strip_prefix("codex_vscode/"))
                        .or_else(|| part.strip_prefix("codex-cli/"))
                })
                .filter(|value| valid_codex_client_version(value))
        })
}

fn client_version_from_url(url: &str) -> Option<&str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "client_version" && valid_codex_client_version(value)).then_some(value)
    })
}

fn valid_codex_client_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.bytes().any(|byte| byte == b'.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

#[cfg(test)]
fn normalize_responses_lite_input(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Bytes,
) -> Bytes {
    if method != Method::POST || !is_responses_generation_url(uri.path()) {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let metadata_lite = crate::responses_lite::enabled(&value);
    if !headers.contains_key(CODEX_RESPONSES_LITE_HEADER) && !metadata_lite {
        return body;
    }
    let Some(object) = value.as_object_mut() else {
        return body;
    };
    // Lite uses client-side tools sequentially. Apply this after official
    // normalization, including requests with no tools, and before Chat conversion.
    object.insert("parallel_tool_calls".into(), Value::Bool(false));
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

fn normalize_official_responses_input(
    provider: &ProviderConfig,
    method: &Method,
    uri: &Uri,
    body: Bytes,
    session_identity: Option<&str>,
) -> Bytes {
    if provider.kind != ProviderKind::OfficialCodex
        || method != Method::POST
        || !uri
            .path_and_query()
            .is_some_and(|value| is_responses_url(value.as_str()))
    {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let normalized_ids = normalize_official_input_item_ids(&mut value);
    if !uri
        .path_and_query()
        .is_some_and(|value| is_responses_generation_url(value.as_str()))
    {
        return if normalized_ids {
            serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
        } else {
            body
        };
    }
    value["store"] = Value::Bool(false);
    value["stream"] = Value::Bool(true);
    if let Some(object) = value.as_object_mut() {
        for key in [
            "max_output_tokens",
            "max_completion_tokens",
            "temperature",
            "top_p",
            "truncation",
            "user",
            "context_management",
            "prompt_cache_options",
            "prompt_cache_retention",
        ] {
            object.remove(key);
        }
        if object
            .get("service_tier")
            .and_then(Value::as_str)
            .is_some_and(|tier| !matches!(tier, "priority" | "ultrafast"))
        {
            object.remove("service_tier");
        }
        if object
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty())
        {
            object
                .entry("parallel_tool_calls")
                .or_insert(Value::Bool(true));
        } else {
            object.remove("parallel_tool_calls");
        }
    }
    if value.get("prompt_cache_key").is_none() {
        if let Some(session_identity) = session_identity {
            value["prompt_cache_key"] = Value::String(session_identity.to_string());
        }
    }
    match value.get_mut("include") {
        Some(Value::Array(include))
            if !include
                .iter()
                .any(|item| item.as_str() == Some("reasoning.encrypted_content")) =>
        {
            include.push(Value::String("reasoning.encrypted_content".to_string()));
        }
        Some(Value::Array(_)) => {}
        None => {
            value["include"] = json!(["reasoning.encrypted_content"]);
        }
        _ => {}
    }
    if let Some(input) = value
        .get("input")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        value["input"] = json!([{
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": input
            }]
        }]);
    }
    if let Some(items) = value.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts {
                    if let Some(object) = part.as_object_mut() {
                        object.remove("prompt_cache_breakpoint");
                    }
                }
            }
            if item.get("role").and_then(Value::as_str) == Some("system") {
                item["role"] = Value::String("developer".to_string());
            }
        }
    }
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

pub(crate) fn normalize_official_input_item_ids(value: &mut Value) -> bool {
    let mut changed = false;
    if let Some(items) = value.get_mut("input").and_then(Value::as_array_mut) {
        for item in items {
            changed |= normalize_official_input_item_id(item);
        }
    }
    if let Some(items) = value
        .pointer_mut("/response/input")
        .and_then(Value::as_array_mut)
    {
        for item in items {
            changed |= normalize_official_input_item_id(item);
        }
    }
    changed
}

fn normalize_official_input_item_id(item: &mut Value) -> bool {
    let Some(object) = item.as_object_mut() else {
        return false;
    };
    let expected_prefix = match object.get("type").and_then(Value::as_str) {
        Some("custom_tool_call") => "ctc_",
        // Reasoning IDs can be bound to encrypted content by the upstream.
        Some("reasoning") => return false,
        Some("function_call") => "fc_",
        Some("message") => "msg_",
        _ => return false,
    };
    let Some(id) = object.get("id").and_then(Value::as_str) else {
        return false;
    };
    if id.starts_with(expected_prefix) {
        return false;
    }
    let suffix = id.split_once('_').map_or(id, |(_, suffix)| suffix);
    object.insert(
        "id".to_string(),
        Value::String(format!("{expected_prefix}{suffix}")),
    );
    true
}

fn official_codex_session_identity(
    provider: &ProviderConfig,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> Option<String> {
    if (provider.kind != ProviderKind::OfficialCodex
        && !codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider))
        || method != Method::POST
        || !uri
            .path_and_query()
            .is_some_and(|value| is_responses_generation_url(value.as_str()))
    {
        return None;
    }
    for header in [
        "session_id",
        "session-id",
        "thread-id",
        "x-session-id",
        "x-client-request-id",
    ] {
        if let Some(value) = headers
            .get(header)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
    }
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let identity = [
        value.get("prompt_cache_key"),
        value.get("session_id"),
        value.pointer("/metadata/session_id"),
        value.get("conversation_id"),
        value.get("thread_id"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(ToOwned::to_owned);
    identity
}

fn official_codex_needs_non_stream_bridge(
    provider: &ProviderConfig,
    method: &Method,
    uri: &Uri,
    body: &[u8],
) -> bool {
    if (provider.kind != ProviderKind::OfficialCodex
        && !codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider))
        || method != Method::POST
        || !uri
            .path_and_query()
            .is_some_and(|value| is_responses_generation_url(value.as_str()))
    {
        return false;
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("stream").and_then(Value::as_bool))
        != Some(true)
}

fn rewrite_model(provider: &ProviderConfig, body: Bytes) -> Bytes {
    if provider.model_map.is_empty() {
        return body;
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(model) = value
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToOwned::to_owned)
    else {
        return body;
    };
    let Some(mapped) = provider.model_map.get(&model).cloned() else {
        return body;
    };
    if mapped == model {
        return body;
    }
    value["model"] = serde_json::Value::String(mapped);
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

fn validate_successful_responses_body(
    transform: ResponseTransform,
    body: &[u8],
) -> Result<(), String> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err("upstream semantic failure: 上游返回了空的成功响应".to_string());
    }
    if looks_like_sse(body) {
        return Ok(());
    }
    let value = serde_json::from_slice::<Value>(body)
        .map_err(|_| "upstream semantic failure: 上游返回了非 JSON 的成功响应".to_string())?;
    if let Some(message) = semantic_failure_message(&value) {
        return Err(format!("upstream semantic failure: {message}"));
    }
    match transform {
        ResponseTransform::ChatCompletionsToResponses => {
            let choice = value
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|choices| choices.first());
            if !choice.is_some_and(|choice| choice.get("message").is_some_and(Value::is_object)) {
                return Err(
                    "upstream semantic failure: Chat Completions 成功响应缺少 choices[0].message"
                        .to_string(),
                );
            }
        }
        ResponseTransform::OfficialCodexStreamToResponse => {
            return Err(
                "upstream semantic failure: 官方 Codex 上游未返回可解析的 SSE 响应".to_string(),
            );
        }
        ResponseTransform::None => {
            let valid_object = value.get("object").and_then(Value::as_str) == Some("response");
            let valid_status = value
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| {
                    matches!(
                        status,
                        "queued"
                            | "in_progress"
                            | "completed"
                            | "incomplete"
                            | "failed"
                            | "cancelled"
                    )
                });
            if !valid_object || !valid_status {
                return Err(
                    "upstream semantic failure: Responses 成功响应不符合 Responses 协议"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

pub(crate) async fn stream_response(
    store: ConfigStore,
    request_id: String,
    provider_id: String,
    upstream: UpstreamResponse,
) -> Response {
    let UpstreamResponse {
        response,
        buffered_body,
        prefetched_body,
        opaque_event_stream,
        status,
        mut headers,
        oauth_refresh_error: _,
        oauth_refresh_failure: _,
        transform,
        tool_context,
        tool_identity,
        chat_messages,
        cached_preflight: _,
        inline_compaction,
    } = upstream;
    if opaque_event_stream {
        return passthrough_stream_response(
            status,
            &headers,
            provider_id,
            response_byte_stream(response, buffered_body, prefetched_body),
        );
    }
    if transform == ResponseTransform::OfficialCodexStreamToResponse && status.is_success() {
        let body = collect_terminal_response_bytes(response_byte_stream(
            response,
            buffered_body,
            prefetched_body,
        ))
        .await;
        let strict_plan = store
            .load()
            .ok()
            .and_then(|c| c.providers.get(&provider_id).cloned())
            .is_some_and(|p| codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&p));
        return match body
            .and_then(|body| {
                if strict_plan && !sse_has_completed_event(&body) {
                    return Err("ChatGPT 套餐响应缺少 response.completed 完成事件".into());
                }
                let mut value = terminal_response_from_sse(&body)?;
                if inline_compaction {
                    adapt_inline_compaction(&mut value)?;
                }
                Ok(value)
            })
            .map(|mut value| {
                tool_identity.restore(&mut value);
                value
            }) {
            Ok(value) => Response::builder()
                .status(status)
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                )
                .header("x-codex-companion-provider", provider_id)
                .body(Body::from(value.to_string()))
                .unwrap_or_else(|error| {
                    text_response(
                        StatusCode::BAD_GATEWAY,
                        format!("response build failed: {error}"),
                    )
                }),
            Err(error) => text_response(
                StatusCode::BAD_GATEWAY,
                format!("invalid official Codex stream: {error}"),
            ),
        };
    }
    if transform == ResponseTransform::ChatCompletionsToResponses {
        if is_event_stream(&headers)
            || buffered_body
                .as_ref()
                .is_some_and(|body| looks_like_sse(body))
        {
            return chat_sse_response(
                provider_id,
                status,
                response_byte_stream(response, buffered_body, prefetched_body),
                tool_context,
                chat_messages,
                store,
                request_id,
            );
        }
        let body =
            String::from_utf8_lossy(buffered_body.as_deref().unwrap_or_default()).into_owned();
        let value = serde_json::from_str::<Value>(&body).unwrap_or_else(|_| {
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": body
                    }
                }]
            })
        });
        let converted = chat_json_to_responses_json(value.clone(), &tool_context);
        let api_service = ApiServiceStore::from_config_store(&store);
        store_non_stream_chat_history(
            &provider_id,
            &converted,
            &value,
            &tool_context,
            &chat_messages,
            Some(&api_service),
        );
        let body = converted.to_string();
        return Response::builder()
            .status(status)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            )
            .header("x-codex-companion-provider", provider_id)
            .body(Body::from(body))
            .unwrap_or_else(|error| {
                text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("response build failed: {error}"),
                )
            });
    }

    let observe_responses_stream = is_event_stream(&headers)
        || buffered_body
            .as_ref()
            .is_some_and(|body| looks_like_sse(body));
    let stream = response_byte_stream(response, buffered_body, prefetched_body);
    let stream = if observe_responses_stream {
        // The relay may add keepalives, so the upstream length no longer applies.
        headers.remove(header::CONTENT_LENGTH);
        responses_sse_observer_stream(
            tool_identity.restore_stream(stream),
            ResponsesSseObserverState::new(store, provider_id.clone(), request_id),
        )
    } else {
        stream
    };
    passthrough_stream_response(status, &headers, provider_id, stream)
}

fn passthrough_stream_response(
    status: StatusCode,
    headers: &HeaderMap,
    provider_id: String,
    stream: ResponseByteStream,
) -> Response {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        if matches!(*name, header::CONNECTION | header::TRANSFER_ENCODING) {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder
        .header("x-codex-companion-provider", provider_id)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|error| {
            text_response(
                StatusCode::BAD_GATEWAY,
                format!("response build failed: {error}"),
            )
        })
}

async fn collect_response_bytes(
    response: Option<reqwest::Response>,
    buffered_body: Option<Bytes>,
    prefetched_body: VecDeque<Bytes>,
) -> Result<Bytes, String> {
    let mut bytes = Vec::new();
    let mut stream = response_byte_stream(response, buffered_body, prefetched_body);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        append_limited_success_response_chunk(&mut bytes, &chunk)?;
    }
    Ok(Bytes::from(bytes))
}

async fn collect_terminal_response_bytes(mut stream: ResponseByteStream) -> Result<Bytes, String> {
    let mut bytes = Vec::new();
    let mut inspection = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        append_limited_success_response_chunk(&mut bytes, &chunk)?;
        inspection.extend_from_slice(&chunk);
        while let Some(boundary) = next_sse_block_boundary(&inspection, false) {
            let terminal = matches!(
                preflight_sse_block(&String::from_utf8_lossy(&inspection[..boundary.block_end])),
                StreamPreflight::Terminal | StreamPreflight::Failure(_)
            );
            inspection.drain(..boundary.drain_len);
            if terminal {
                return Ok(Bytes::from(bytes));
            }
        }
    }
    Ok(Bytes::from(bytes))
}

fn chat_sse_response(
    provider_id: String,
    status: StatusCode,
    upstream: ResponseByteStream,
    tool_context: ChatToolContext,
    chat_messages: Vec<Value>,
    store: ConfigStore,
    request_id: String,
) -> Response {
    let state = ChatSseTransformState::new(provider_id.clone(), tool_context, chat_messages)
        .with_observer(store, request_id);
    let stream = chat_sse_to_responses_stream(upstream, state);
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .header("x-codex-companion-provider", provider_id)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|error| {
            text_response(
                StatusCode::BAD_GATEWAY,
                format!("response build failed: {error}"),
            )
        })
}

fn response_byte_stream(
    response: Option<reqwest::Response>,
    buffered_body: Option<Bytes>,
    prefetched_body: VecDeque<Bytes>,
) -> ResponseByteStream {
    if let Some(body) = buffered_body {
        return Box::pin(
            stream::iter(prefetched_body.into_iter().map(Ok))
                .chain(stream::once(async move { Ok(body) })),
        );
    }
    let prefetched = stream::iter(prefetched_body.into_iter().map(Ok));
    let tail: ResponseByteStream = match response {
        Some(response) => {
            idle_timeout_stream(Box::pin(response.bytes_stream().map_err(io::Error::other)))
        }
        None => Box::pin(stream::empty()),
    };
    Box::pin(prefetched.chain(tail))
}

fn idle_timeout_stream(upstream: ResponseByteStream) -> ResponseByteStream {
    idle_timeout_stream_with_timeout(upstream, STREAM_IDLE_TIMEOUT)
}

fn idle_timeout_stream_with_timeout(
    upstream: ResponseByteStream,
    idle_timeout: Duration,
) -> ResponseByteStream {
    Box::pin(stream::unfold(
        (upstream, false),
        move |(mut upstream, timed_out)| async move {
            if timed_out {
                return None;
            }
            match tokio::time::timeout(idle_timeout, upstream.next()).await {
                Ok(Some(chunk)) => Some((chunk, (upstream, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(io::Error::new(io::ErrorKind::TimedOut, "上游流空闲超时")),
                    (upstream, true),
                )),
            }
        },
    ))
}

fn responses_sse_observer_stream(
    upstream: ResponseByteStream,
    state: ResponsesSseObserverState,
) -> ResponseByteStream {
    responses_sse_observer_stream_with_keepalive(upstream, state, STREAM_KEEPALIVE_INTERVAL)
}

fn responses_sse_observer_stream_with_keepalive(
    upstream: ResponseByteStream,
    state: ResponsesSseObserverState,
    keepalive_interval: Duration,
) -> ResponseByteStream {
    Box::pin(stream::unfold(
        (state, upstream),
        move |(mut state, mut upstream)| async move {
            if let Some(bytes) = state.pending.pop_front() {
                return Some((Ok(bytes), (state, upstream)));
            }
            if state.terminal {
                return None;
            }
            // Never inject bytes inside an unfinished upstream SSE frame. A data
            // event (not just a comment) also wakes clients timing parsed events.
            let next = if state.buffer.is_empty() && !state.inspection_disabled {
                match tokio::time::timeout(keepalive_interval, upstream.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        return Some((Ok(Bytes::from_static(STREAM_KEEPALIVE)), (state, upstream)));
                    }
                }
            } else {
                upstream.next().await
            };
            match next {
                Some(Ok(chunk)) => {
                    state.push_chunk(&chunk);
                    if state.strict_plan && !state.pending.is_empty() {
                        // Do not let an invalid terminal event reach the client
                        // before its replacement failure frame.
                        return state
                            .pending
                            .pop_front()
                            .map(|bytes| (Ok(bytes), (state, upstream)));
                    }
                    Some((Ok(chunk), (state, upstream)))
                }
                Some(Err(error)) => {
                    state.fail_incomplete(&format!("上游流读取失败: {error}"));
                    state
                        .pending
                        .pop_front()
                        .map(|bytes| (Ok(bytes), (state, upstream)))
                }
                None => {
                    state.finish_stream();
                    state
                        .pending
                        .pop_front()
                        .map(|bytes| (Ok(bytes), (state, upstream)))
                }
            }
        },
    ))
}

#[derive(Debug)]
struct ResponsesSseObserverState {
    buffer: Vec<u8>,
    pending: VecDeque<Bytes>,
    max_frame_bytes: usize,
    inspection_disabled: bool,
    terminal: bool,
    failure_recorded: bool,
    first_response_recorded: bool,
    strict_plan: bool,
    started_at: Instant,
    response_id: String,
    model: String,
    store: ConfigStore,
    api_service: ApiServiceStore,
    provider_id: String,
    request_id: String,
}

impl ResponsesSseObserverState {
    fn new(store: ConfigStore, provider_id: String, request_id: String) -> Self {
        Self {
            buffer: Vec::new(),
            pending: VecDeque::new(),
            max_frame_bytes: MAX_SSE_FRAME_BYTES,
            inspection_disabled: false,
            terminal: false,
            failure_recorded: false,
            first_response_recorded: false,
            strict_plan: store
                .load()
                .ok()
                .and_then(|c| c.providers.get(&provider_id).cloned())
                .is_some_and(|p| codex_companion_provider::chatgpt_plan::is_chatgpt_plan(&p)),
            started_at: Instant::now(),
            response_id: "resp_codex_companion".to_string(),
            model: String::new(),
            api_service: ApiServiceStore::from_config_store(&store),
            store,
            provider_id,
            request_id,
        }
    }

    #[cfg(test)]
    fn with_frame_limit(mut self, max_frame_bytes: usize) -> Self {
        self.max_frame_bytes = max_frame_bytes;
        self
    }

    fn push_chunk(&mut self, chunk: &[u8]) {
        if self.inspection_disabled {
            return;
        }
        let mut remaining = chunk;
        while !remaining.is_empty() && !self.inspection_disabled {
            let available = self.max_frame_bytes.saturating_sub(self.buffer.len());
            if available == 0 {
                self.disable_inspection();
                return;
            }
            let take = available.min(remaining.len());
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            self.process_buffered_blocks(false);
        }
    }

    fn process_buffered_blocks(&mut self, end_of_stream: bool) {
        while let Some(boundary) = next_sse_block_boundary(&self.buffer, end_of_stream) {
            if sse_frame_limit_reached(boundary.block_end, self.max_frame_bytes) {
                self.disable_inspection();
                return;
            }
            let block = String::from_utf8_lossy(&self.buffer[..boundary.block_end]).into_owned();
            self.buffer.drain(..boundary.drain_len);
            self.process_block(&block);
        }
        if sse_frame_limit_reached(self.buffer.len(), self.max_frame_bytes) {
            self.disable_inspection();
        }
    }

    fn disable_inspection(&mut self) {
        self.buffer.clear();
        self.inspection_disabled = true;
    }

    fn process_block(&mut self, block: &str) {
        if self.terminal {
            return;
        }
        let data = block
            .split(['\r', '\n'])
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            return;
        };
        if let Some(id) = value
            .pointer("/response/id")
            .or_else(|| value.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            self.response_id = id.to_string();
        }
        if let Some(model) = value
            .pointer("/response/model")
            .or_else(|| value.get("model"))
            .and_then(Value::as_str)
        {
            self.model = model.to_string();
        }
        match value.get("type").and_then(Value::as_str) {
            Some(event_type) => {
                if !self.first_response_recorded
                    && (event_type.starts_with("response.output")
                        || event_type.starts_with("response.content")
                        || event_type == "response.completed")
                {
                    self.first_response_recorded = true;
                    let _ = self.api_service.record_first_response(
                        &self.request_id,
                        self.started_at
                            .elapsed()
                            .as_millis()
                            .try_into()
                            .unwrap_or(u64::MAX),
                    );
                }
                match event_type {
                    "response.incomplete" | "response.done" if self.strict_plan => {
                        self.fail_incomplete("ChatGPT 套餐响应缺少 response.completed 完成事件")
                    }
                    "response.completed" | "response.incomplete" => self.terminal = true,
                    "response.failed" | "error" => {
                        self.terminal = true;
                        self.record_failure(&compact_json_error(&value));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn finish_stream(&mut self) {
        if self.inspection_disabled {
            return;
        }
        self.process_buffered_blocks(true);
        if self.inspection_disabled {
            return;
        }
        if !self.buffer.is_empty() {
            let block = String::from_utf8_lossy(&self.buffer).into_owned();
            self.buffer.clear();
            self.process_block(&block);
        }
        if !self.terminal {
            self.fail_incomplete("上游流在完成事件前中断");
        }
    }

    fn fail_incomplete(&mut self, detail: &str) {
        if self.terminal {
            return;
        }
        self.terminal = true;
        self.record_failure(detail);
        let event = json!({
            "type": "response.failed",
            "response": {
                "id": self.response_id,
                "object": "response",
                "status": "failed",
                "model": self.model,
                "output": [],
                "error": {
                    "code": "upstream_stream_incomplete",
                    "message": detail
                }
            }
        });
        self.pending
            .push_back(Bytes::from(format!("data: {event}\n\n")));
    }

    fn record_failure(&mut self, detail: &str) {
        if self.failure_recorded {
            return;
        }
        self.failure_recorded = true;
        let detail = detail.trim();
        let message = format!("[{}] upstream_stream_incomplete: {detail}", self.request_id);
        let failure = classify_failure(None, &message);
        crate::events::update_health(&self.store, &self.provider_id, |health| {
            mark_failure(health, &failure, message.clone());
            if failure.cooldown {
                if let Some(seconds) = codex_companion_health::failure_retry_after_seconds(detail) {
                    codex_companion_health::extend_cooldown(health, seconds);
                }
            }
        });
        crate::events::append_event(
            &self.store,
            "error",
            Some(self.provider_id.clone()),
            message,
        );
        let _ = self.api_service.record_stream_outcome(
            &self.request_id,
            "failed",
            Some(if detail.is_empty() {
                "upstream_stream_failed"
            } else {
                detail
            }),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SseBlockBoundary {
    pub(crate) block_end: usize,
    pub(crate) drain_len: usize,
}

pub(crate) fn next_sse_block_boundary(
    buffer: &[u8],
    end_of_stream: bool,
) -> Option<SseBlockBoundary> {
    let mut index = 0;
    while index < buffer.len() {
        let Some(offset) = memchr::memchr2(b'\r', b'\n', &buffer[index..]) else {
            return None;
        };
        index += offset;
        let Some(first_len) = sse_line_ending_len(buffer, index, end_of_stream) else {
            index += 1;
            continue;
        };
        let second_start = index + first_len;
        if let Some(second_len) = sse_line_ending_len(buffer, second_start, end_of_stream) {
            return Some(SseBlockBoundary {
                block_end: index,
                drain_len: second_start + second_len,
            });
        }
        index = second_start;
    }
    None
}

fn sse_line_ending_len(buffer: &[u8], index: usize, end_of_stream: bool) -> Option<usize> {
    match buffer.get(index) {
        Some(b'\n') => Some(1),
        Some(b'\r') => match buffer.get(index + 1) {
            Some(b'\n') => Some(2),
            Some(_) => Some(1),
            None if end_of_stream => Some(1),
            None => None,
        },
        _ => None,
    }
}

fn sse_frame_limit_reached(frame_bytes: usize, max_frame_bytes: usize) -> bool {
    frame_bytes >= max_frame_bytes
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

fn looks_like_sse(body: &[u8]) -> bool {
    let start = body
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(body.len());
    let body = &body[start..];
    [
        b"data:".as_slice(),
        b"event:".as_slice(),
        b"id:".as_slice(),
        b"retry:".as_slice(),
    ]
    .into_iter()
    .any(|prefix| body.starts_with(prefix))
        || body.starts_with(b":")
}

fn could_start_sse_frame(body: &[u8]) -> bool {
    let start = body
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(body.len());
    let body = &body[start..];
    if body.is_empty() {
        return true;
    }
    [
        b"data:".as_slice(),
        b"event:".as_slice(),
        b"id:".as_slice(),
        b"retry:".as_slice(),
    ]
    .into_iter()
    .any(|prefix| body.starts_with(prefix) || prefix.starts_with(body))
        || body.starts_with(b":")
}

fn sse_has_completed_event(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|v| v["type"] == "response.completed")
        })
}

fn terminal_response_from_sse(body: &[u8]) -> Result<Value, String> {
    std::str::from_utf8(body).map_err(|error| format!("invalid UTF-8: {error}"))?;
    let mut failure = None;
    let mut output_items = BTreeMap::<u64, Value>::new();
    let mut remaining = body;
    while !remaining.is_empty() {
        let event = if let Some(boundary) = next_sse_block_boundary(remaining, true) {
            let event = &remaining[..boundary.block_end];
            remaining = &remaining[boundary.drain_len..];
            event
        } else {
            let event = remaining;
            remaining = &[];
            event
        };
        let event = std::str::from_utf8(event).expect("full SSE body was validated as UTF-8");
        let data = event
            .split(['\r', '\n'])
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("response.output_item.done") => {
                if let (Some(index), Some(item)) = (
                    value.get("output_index").and_then(Value::as_u64),
                    value.get("item").cloned(),
                ) {
                    output_items.insert(index, item);
                }
            }
            Some("response.completed" | "response.incomplete") => {
                let mut response = value
                    .get("response")
                    .cloned()
                    .ok_or_else(|| "terminal event did not include a response".to_string())?;
                if response
                    .get("output")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                    && !output_items.is_empty()
                {
                    response["output"] = Value::Array(output_items.into_values().collect());
                }
                return Ok(response);
            }
            Some("response.failed" | "error") => {
                failure = Some(compact_json_error(&value));
            }
            _ => {}
        }
    }
    Err(failure.unwrap_or_else(|| "stream ended without a terminal response event".to_string()))
}

pub(crate) fn semantic_failure_message(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
        return Some(compact_json_error(error));
    }
    if object
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status == "failed")
    {
        return Some(compact_json_error(value));
    }
    if object
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "error" | "response.failed"))
    {
        return Some(compact_json_error(value));
    }
    None
}

fn compact_json_error(value: &Value) -> String {
    let error = value
        .pointer("/response/error")
        .or_else(|| value.get("error"))
        .unwrap_or(value);
    let mut codes = ["code", "type"]
        .into_iter()
        .filter_map(|key| error.get(key).and_then(Value::as_str))
        .map(|s| s.chars().take(80).collect::<String>())
        .collect::<Vec<_>>();
    codes.dedup();
    let codes = codes.join(" ");
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
        .or_else(|| {
            value
                .pointer("/response/error/message")
                .and_then(Value::as_str)
        })
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| value.to_string());
    let message: String = redact_sensitive_text(format!("{codes} {message}").trim())
        .chars()
        .take(MAX_UPSTREAM_ERROR_MESSAGE_CHARS)
        .collect();
    if let Some(seconds) = codex_companion_health::failure_retry_after_seconds(&value.to_string()) {
        return json!({"error":{"message":message,"retry_after_seconds":seconds}}).to_string();
    }
    message
}

fn response_transform(provider: &ProviderConfig, method: &Method, uri: &Uri) -> ResponseTransform {
    if method == Method::POST
        && uri
            .path_and_query()
            .is_some_and(|value| is_responses_generation_url(value.as_str()))
        && provider_endpoint_is_chat_completions(&provider.base_url)
    {
        ResponseTransform::ChatCompletionsToResponses
    } else {
        ResponseTransform::None
    }
}

fn is_responses_url(url: &str) -> bool {
    url.split('?')
        .next()
        .is_some_and(|path| path.ends_with("/responses") || path.ends_with("/responses/compact"))
}

fn is_responses_generation_url(url: &str) -> bool {
    url.split('?')
        .next()
        .is_some_and(|path| path.ends_with("/responses"))
}

fn chat_completions_url(provider: &ProviderConfig, upstream: &str) -> String {
    if provider_base_url_is_endpoint(&provider.base_url) {
        return upstream.to_string();
    }
    let query = upstream
        .split_once('?')
        .map(|(_, query)| query)
        .filter(|query| !query.is_empty());
    let base = provider.base_url.trim_end_matches('/');
    let mut url = if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    };
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

fn provider_supports_chat_prompt_cache_key(provider: &ProviderConfig) -> bool {
    let Ok(url) = url::Url::parse(provider.base_url.trim()) else {
        return false;
    };
    match url.host_str().map(str::to_ascii_lowercase).as_deref() {
        Some("api.openai.com") => true,
        Some("api.kimi.com") => {
            let path = url.path().trim_end_matches('/');
            path == "/coding" || path.starts_with("/coding/")
        }
        _ => false,
    }
}

const TOOL_SEARCH_PROXY_NAME: &str = "tool_search";
const CUSTOM_TOOL_INPUT_FIELD: &str = "input";
const CHAT_TOOL_NAME_MAX_LEN: usize = 64;
const CHAT_HISTORY_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatToolKind {
    Function,
    Namespace,
    Custom,
    ToolSearch,
}

#[derive(Debug, Clone)]
struct ChatToolSpec {
    kind: ChatToolKind,
    name: String,
    namespace: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ChatToolContext {
    chat_tools: Vec<Value>,
    seen_chat_names: HashSet<String>,
    chat_name_to_spec: HashMap<String, ChatToolSpec>,
    namespace_name_to_chat_name: HashMap<(String, String), String>,
    pending_namespaces: Vec<(String, Value)>,
    declaration_order: Vec<(Option<String>, String)>,
}

impl ChatToolContext {
    #[cfg(test)]
    fn from_request(value: &Value) -> Self {
        Self::from_request_with_previous(value, None)
    }

    fn from_request_with_previous(value: &Value, previous: Option<&Self>) -> Self {
        let mut context = Self::default();
        if let Some(tools) = value.get("tools").and_then(Value::as_array) {
            for tool in tools {
                context.add_response_tool(tool);
            }
        }
        collect_additional_tools(value, &mut context);
        if let Some(input) = value.get("input") {
            collect_tool_search_output_tools(input, &mut context);
        }
        if let Some(previous) = previous {
            for tool in &previous.chat_tools {
                let Some(spec) = tool
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .and_then(|name| previous.lookup(name))
                else {
                    continue;
                };
                if let Some(namespace) = spec.namespace.as_ref() {
                    let mut original = tool.clone();
                    original["function"]["name"] = json!(spec.name);
                    context.add_namespace_tool(&json!({
                        "name":namespace, "tools":[original]
                    }));
                } else {
                    context.add_chat_tool(spec.name.clone(), spec.clone(), tool.clone());
                }
            }
        }
        // Reserve all top-level declarations before allocating namespace names.
        // Sorting makes colliding namespace aliases stable across catalog order.
        let mut pending = std::mem::take(&mut context.pending_namespaces);
        pending.sort_by_key(|(namespace, tool)| (namespace.clone(), response_tool_name(tool)));
        for (namespace, tool) in pending {
            context.add_function_tool(&tool, Some(&namespace));
        }
        let positions = context
            .declaration_order
            .iter()
            .enumerate()
            .map(|(index, (namespace, name))| {
                (
                    context.chat_name_for_response_function(name, namespace.as_deref()),
                    index,
                )
            })
            .collect::<HashMap<_, _>>();
        context.chat_tools.sort_by_key(|tool| {
            tool.pointer("/function/name")
                .and_then(Value::as_str)
                .and_then(|name| positions.get(name))
                .copied()
                .unwrap_or(usize::MAX)
        });
        context
    }

    fn to_persisted(&self) -> Value {
        let specs = self
            .chat_name_to_spec
            .iter()
            .map(|(chat_name, spec)| {
                json!({
                    "chatName": chat_name,
                    "kind": match spec.kind {
                        ChatToolKind::Function => "function",
                        ChatToolKind::Namespace => "namespace",
                        ChatToolKind::Custom => "custom",
                        ChatToolKind::ToolSearch => "tool_search",
                    },
                    "name": spec.name,
                    "namespace": spec.namespace,
                })
            })
            .collect::<Vec<_>>();
        json!({ "chatTools": self.chat_tools, "specs": specs })
    }

    fn from_persisted(value: &Value) -> Self {
        let mut context = Self::default();
        let tools = value
            .get("chatTools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let specs = value
            .get("specs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for spec in specs {
            let Some(chat_name) = spec.get("chatName").and_then(Value::as_str) else {
                continue;
            };
            let kind = match spec.get("kind").and_then(Value::as_str) {
                Some("custom") => ChatToolKind::Custom,
                Some("namespace") => ChatToolKind::Namespace,
                Some("tool_search") => ChatToolKind::ToolSearch,
                _ => ChatToolKind::Function,
            };
            let name = spec
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(chat_name)
                .to_string();
            let namespace = spec
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::to_string);
            let chat_tool = tools
                .iter()
                .find(|tool| {
                    tool.pointer("/function/name").and_then(Value::as_str) == Some(chat_name)
                })
                .cloned()
                .unwrap_or_else(
                    || json!({ "type": "function", "function": { "name": chat_name } }),
                );
            context.add_chat_tool(
                chat_name.to_string(),
                ChatToolSpec {
                    kind,
                    name,
                    namespace,
                },
                chat_tool,
            );
        }
        context
    }

    fn lookup(&self, chat_name: &str) -> Option<&ChatToolSpec> {
        self.chat_name_to_spec.get(chat_name)
    }

    fn chat_name_for_response_function(&self, name: &str, namespace: Option<&str>) -> String {
        let Some(namespace) = namespace.filter(|value| !value.is_empty()) else {
            return name.to_string();
        };
        self.namespace_name_to_chat_name
            .get(&(namespace.to_string(), name.to_string()))
            .cloned()
            .unwrap_or_else(|| flatten_namespace_tool_name(namespace, name))
    }

    fn add_chat_tool(&mut self, chat_name: String, spec: ChatToolSpec, chat_tool: Value) {
        if chat_name.trim().is_empty() || !self.seen_chat_names.insert(chat_name.clone()) {
            return;
        }
        let identity = (spec.namespace.clone(), spec.name.clone());
        if !self.declaration_order.contains(&identity) {
            self.declaration_order.push(identity);
        }
        if let Some(namespace) = spec.namespace.as_ref() {
            self.namespace_name_to_chat_name
                .insert((namespace.clone(), spec.name.clone()), chat_name.clone());
        }
        self.chat_name_to_spec.insert(chat_name, spec);
        self.chat_tools.push(chat_tool);
    }

    fn add_function_tool(&mut self, tool: &Value, namespace: Option<&str>) {
        let Some(name) = response_tool_name(tool) else {
            return;
        };
        if namespace.is_some_and(|namespace| {
            self.namespace_name_to_chat_name
                .contains_key(&(namespace.to_owned(), name.clone()))
        }) {
            return;
        }
        let mut chat_name = namespace
            .map(|namespace| flatten_namespace_tool_name(namespace, &name))
            .unwrap_or_else(|| name.clone());
        if let Some(namespace) = namespace {
            let identity = json!([namespace, name]).to_string();
            let digest = format!("{:x}", Sha256::digest(identity.as_bytes()));
            let mut attempt = 0u32;
            while self.seen_chat_names.contains(&chat_name) {
                chat_name = format!("ns_{}_{attempt}", &digest[..40]);
                attempt += 1;
            }
        }
        let Some(chat_tool) = response_function_tool_to_chat_tool(tool, &chat_name) else {
            return;
        };
        self.add_chat_tool(
            chat_name,
            ChatToolSpec {
                kind: if namespace.is_some() {
                    ChatToolKind::Namespace
                } else {
                    ChatToolKind::Function
                },
                name,
                namespace: namespace.map(ToOwned::to_owned),
            },
            chat_tool,
        );
    }

    fn add_custom_tool(&mut self, tool: &Value) {
        let Some(name) = response_tool_name(tool) else {
            return;
        };
        let original = serde_json::to_string(tool).unwrap_or_default();
        let description = format!(
            "{}\n\nOriginal tool definition:\n{}",
            tool.get("description")
                .and_then(Value::as_str)
                .unwrap_or("Pass raw string input to the original custom tool."),
            original
        );
        let chat_tool = json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {
                    "type": "object",
                    "properties": {
                        CUSTOM_TOOL_INPUT_FIELD: {
                            "type": "string",
                            "description": "Raw string input for the original custom tool."
                        }
                    },
                    "required": [CUSTOM_TOOL_INPUT_FIELD]
                }
            }
        });
        self.add_chat_tool(
            name.clone(),
            ChatToolSpec {
                kind: ChatToolKind::Custom,
                name,
                namespace: None,
            },
            chat_tool,
        );
    }

    fn add_tool_search(&mut self) {
        self.add_chat_tool(
            TOOL_SEARCH_PROXY_NAME.to_string(),
            ChatToolSpec {
                kind: ChatToolKind::ToolSearch,
                name: TOOL_SEARCH_PROXY_NAME.to_string(),
                namespace: None,
            },
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME,
                    "description": "Search and load Codex tools, plugins, connectors, and MCP namespaces for the current task.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["query"]
                    }
                }
            }),
        );
    }

    fn add_namespace_tool(&mut self, tool: &Value) {
        let Some(namespace) = tool.get("name").and_then(Value::as_str) else {
            return;
        };
        let Some(children) = tool
            .get("tools")
            .or_else(|| tool.get("children"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for child in children {
            if child.get("type").and_then(Value::as_str) == Some("function") {
                if let Some(name) = response_tool_name(child) {
                    let identity = (Some(namespace.to_owned()), name);
                    if !self.declaration_order.contains(&identity) {
                        self.declaration_order.push(identity);
                    }
                }
                self.pending_namespaces
                    .push((namespace.to_owned(), child.clone()));
            }
        }
    }

    fn add_response_tool(&mut self, tool: &Value) {
        match tool {
            Value::String(name) => self.add_custom_tool(&json!({
                "type": "custom",
                "name": name
            })),
            Value::Object(_) => match tool.get("type").and_then(Value::as_str) {
                Some("function") => self.add_function_tool(tool, None),
                Some("custom") => self.add_custom_tool(tool),
                Some("tool_search") => self.add_tool_search(),
                Some("namespace") => self.add_namespace_tool(tool),
                _ => {}
            },
            _ => {}
        }
    }
}

fn collect_additional_tools(value: &Value, context: &mut ChatToolContext) {
    match value {
        Value::Object(object) => {
            if let Some(tools) = object.get("additional_tools").and_then(Value::as_array) {
                for tool in tools {
                    context.add_response_tool(tool);
                }
            }
            for key in ["input", "override", "overrides"] {
                if let Some(child) = object.get(key) {
                    collect_additional_tools(child, context);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_additional_tools(item, context);
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
struct ChatHistoryEntry {
    messages: Vec<Value>,
    tool_context: ChatToolContext,
}

impl ChatHistoryEntry {
    fn from_persisted(messages: Value, tool_context: Value) -> Option<Self> {
        Some(Self {
            messages: messages.as_array()?.clone(),
            tool_context: ChatToolContext::from_persisted(&tool_context),
        })
    }
}

#[derive(Debug, Default)]
struct ChatHistoryStore {
    entries: HashMap<String, ChatHistoryEntry>,
    order: VecDeque<String>,
}

static CHAT_HISTORY: OnceLock<Mutex<ChatHistoryStore>> = OnceLock::new();

fn chat_history_key(provider_id: &str, response_id: &str) -> String {
    format!("{provider_id}:{response_id}")
}

fn load_chat_history(
    provider_id: &str,
    response_id: &str,
    persistent: Option<&ApiServiceStore>,
) -> Option<ChatHistoryEntry> {
    let store = CHAT_HISTORY.get_or_init(|| Mutex::new(ChatHistoryStore::default()));
    let cached = store
        .lock()
        .ok()?
        .entries
        .get(&chat_history_key(provider_id, response_id))
        .cloned();
    if cached.is_some() {
        return cached;
    }
    let (messages, tool_context) = persistent?
        .load_chat_history(provider_id, response_id)
        .ok()
        .flatten()?;
    let entry = ChatHistoryEntry::from_persisted(messages, tool_context)?;
    cache_chat_history(provider_id, response_id, entry.clone());
    Some(entry)
}

fn store_chat_history(
    provider_id: &str,
    response_id: &str,
    entry: ChatHistoryEntry,
    persistent: Option<&ApiServiceStore>,
) {
    if response_id.trim().is_empty() {
        return;
    }
    if let Some(persistent) = persistent {
        let _ = persistent.store_chat_history(
            provider_id,
            response_id,
            &Value::Array(entry.messages.clone()),
            &entry.tool_context.to_persisted(),
        );
    }
    cache_chat_history(provider_id, response_id, entry);
}

fn cache_chat_history(provider_id: &str, response_id: &str, entry: ChatHistoryEntry) {
    let store = CHAT_HISTORY.get_or_init(|| Mutex::new(ChatHistoryStore::default()));
    let Ok(mut store) = store.lock() else {
        return;
    };
    let key = chat_history_key(provider_id, response_id);
    if !store.entries.contains_key(&key) {
        store.order.push_back(key.clone());
    }
    store.entries.insert(key, entry);
    while store.entries.len() > CHAT_HISTORY_CAPACITY {
        let Some(oldest) = store.order.pop_front() else {
            break;
        };
        store.entries.remove(&oldest);
    }
}

#[cfg(test)]
fn responses_body_to_chat_completions(
    body: Bytes,
    provider_id: &str,
    prompt_cache_enabled: bool,
) -> (Bytes, ChatToolContext, Vec<Value>) {
    responses_body_to_chat_completions_with_store(body, provider_id, prompt_cache_enabled, None)
}

fn responses_body_to_chat_completions_with_store(
    body: Bytes,
    provider_id: &str,
    prompt_cache_enabled: bool,
    persistent: Option<&ApiServiceStore>,
) -> (Bytes, ChatToolContext, Vec<Value>) {
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return (body, ChatToolContext::default(), Vec::new());
    };
    let Some(object) = value.as_object() else {
        return (body, ChatToolContext::default(), Vec::new());
    };
    let previous = object
        .get("previous_response_id")
        .and_then(Value::as_str)
        .and_then(|response_id| load_chat_history(provider_id, response_id, persistent));
    let tool_context = ChatToolContext::from_request_with_previous(
        &value,
        previous.as_ref().map(|entry| &entry.tool_context),
    );

    let mut output = serde_json::Map::new();
    copy_json_field(object, &mut output, "model");
    copy_json_field(object, &mut output, "temperature");
    copy_json_field(object, &mut output, "top_p");
    copy_json_field(object, &mut output, "presence_penalty");
    copy_json_field(object, &mut output, "frequency_penalty");
    copy_json_field(object, &mut output, "parallel_tool_calls");
    copy_json_field(object, &mut output, "response_format");
    copy_json_field(object, &mut output, "metadata");
    if let Some(reasoning_effort) = object
        .get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .or_else(|| object.get("reasoning_effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
    {
        output.insert(
            "reasoning_effort".to_string(),
            Value::String(reasoning_effort.to_string()),
        );
    }
    if prompt_cache_enabled {
        let prompt_cache_key = object
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .or_else(|| {
                object
                    .get("metadata")
                    .and_then(|metadata| metadata.get("session_id"))
                    .and_then(Value::as_str)
            })
            .or_else(|| object.get("conversation_id").and_then(Value::as_str))
            .or_else(|| object.get("thread_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(prompt_cache_key) = prompt_cache_key {
            output.insert(
                "prompt_cache_key".to_string(),
                Value::String(prompt_cache_key.to_string()),
            );
        }
    }
    if let Some(max_output_tokens) = object.get("max_output_tokens") {
        output.insert("max_tokens".to_string(), max_output_tokens.clone());
    }
    // Responses API 语义：省略 stream 表示非流式 JSON，不能默认成流式。
    output.insert(
        "stream".to_string(),
        object.get("stream").cloned().unwrap_or(Value::Bool(false)),
    );
    if let Some(stream_options) = object.get("stream_options") {
        output.insert("stream_options".to_string(), stream_options.clone());
    } else if output
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        output.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
    }

    let mut messages = previous
        .as_ref()
        .map(|entry| entry.messages.clone())
        .unwrap_or_default();
    if let Some(previous) = previous.as_ref() {
        for message in &mut messages {
            for call in message
                .get_mut("tool_calls")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let spec = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .and_then(|name| previous.tool_context.lookup(name));
                if let Some(spec) = spec.filter(|spec| spec.namespace.is_some()) {
                    call["function"]["name"] = json!(tool_context
                        .chat_name_for_response_function(&spec.name, spec.namespace.as_deref(),));
                }
            }
        }
    }
    if messages.is_empty() {
        if let Some(instructions) = object.get("instructions").and_then(value_text) {
            if !instructions.is_empty() {
                messages.push(json!({ "role": "system", "content": instructions }));
            }
        }
    }
    append_response_input_messages(object.get("input"), &mut messages, &tool_context);
    // Compaction may leave an image-only turn as an empty text placeholder.
    // Preserve assistant/tool messages and all nonempty user content verbatim.
    messages
        .retain(|message| !(message["role"] == "user" && message["content"].as_str() == Some("")));
    if messages.is_empty() {
        messages.push(json!({ "role": "user", "content": "" }));
    }
    output.insert("messages".to_string(), Value::Array(messages.clone()));

    if !tool_context.chat_tools.is_empty() {
        output.insert(
            "tools".to_string(),
            Value::Array(tool_context.chat_tools.clone()),
        );
        if let Some(tool_choice) = object.get("tool_choice") {
            output.insert(
                "tool_choice".to_string(),
                response_tool_choice_to_chat(tool_choice, &tool_context),
            );
        }
    } else {
        output.remove("parallel_tool_calls");
    }

    let converted = serde_json::to_vec(&Value::Object(output))
        .map(Bytes::from)
        .unwrap_or(body);
    (converted, tool_context, messages)
}

fn copy_json_field(
    source: &serde_json::Map<String, Value>,
    target: &mut serde_json::Map<String, Value>,
    name: &str,
) {
    if let Some(value) = source.get(name).filter(|value| !value.is_null()) {
        target.insert(name.to_string(), value.clone());
    }
}

fn append_response_input_messages(
    input: Option<&Value>,
    messages: &mut Vec<Value>,
    tool_context: &ChatToolContext,
) {
    let mut pending_tool_calls = Vec::new();
    let mut pending_tool_media = Vec::new();
    let mut pending_reasoning = None;
    let mut last_assistant_index = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
    match input {
        Some(Value::String(text)) => {
            messages.push(json!({ "role": "user", "content": text }));
            last_assistant_index = None;
        }
        Some(Value::Array(items)) => {
            for item in items {
                append_response_input_item(
                    item,
                    messages,
                    &mut pending_tool_calls,
                    &mut pending_tool_media,
                    &mut pending_reasoning,
                    &mut last_assistant_index,
                    tool_context,
                );
            }
        }
        Some(Value::Object(_)) => append_response_input_item(
            input.expect("object input"),
            messages,
            &mut pending_tool_calls,
            &mut pending_tool_media,
            &mut pending_reasoning,
            &mut last_assistant_index,
            tool_context,
        ),
        _ => {}
    }
    flush_pending_tool_calls(
        messages,
        &mut pending_tool_calls,
        &mut pending_reasoning,
        &mut last_assistant_index,
    );
    flush_pending_tool_media(messages, &mut pending_tool_media);
    attach_pending_reasoning_to_previous_assistant(
        messages,
        last_assistant_index,
        &mut pending_reasoning,
    );
}

fn append_response_input_item(
    item: &Value,
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_tool_media: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
    tool_context: &ChatToolContext,
) {
    let Some(object) = item.as_object() else {
        flush_pending_tool_calls(
            messages,
            pending_tool_calls,
            pending_reasoning,
            last_assistant_index,
        );
        flush_pending_tool_media(messages, pending_tool_media);
        attach_pending_reasoning_to_previous_assistant(
            messages,
            *last_assistant_index,
            pending_reasoning,
        );
        if let Some(text) = value_text(item) {
            messages.push(json!({ "role": "user", "content": text }));
            *last_assistant_index = None;
        }
        return;
    };
    match object.get("type").and_then(Value::as_str) {
        Some("function_call") => {
            flush_pending_tool_media(messages, pending_tool_media);
            let call_id = response_call_id(object);
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let namespace = object.get("namespace").and_then(Value::as_str);
            pending_tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": tool_context.chat_name_for_response_function(name, namespace),
                    "arguments": json_argument_string(object.get("arguments"))
                }
            }));
        }
        Some("custom_tool_call") => {
            flush_pending_tool_media(messages, pending_tool_media);
            let input = object
                .get("input")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            pending_tool_calls.push(json!({
                "id": response_call_id(object),
                "type": "function",
                "function": {
                    "name": object.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "arguments": serde_json::to_string(&json!({ CUSTOM_TOOL_INPUT_FIELD: input }))
                        .unwrap_or_else(|_| "{}".to_string())
                }
            }));
        }
        Some("tool_search_call") => {
            flush_pending_tool_media(messages, pending_tool_media);
            pending_tool_calls.push(json!({
                "id": response_call_id(object),
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_PROXY_NAME,
                    "arguments": json_argument_string(object.get("arguments"))
                }
            }));
        }
        Some("reasoning") => {
            append_pending_reasoning(pending_reasoning, response_reasoning_item_text(item));
        }
        Some("message") | None => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            flush_pending_tool_media(messages, pending_tool_media);
            let role = object.get("role").and_then(Value::as_str).unwrap_or("user");
            let role = match role {
                "assistant" => "assistant",
                "system" | "developer" => "system",
                "tool" => "tool",
                _ => "user",
            };
            let content = object
                .get("content")
                .and_then(message_content_text)
                .unwrap_or_default();
            let mut message = json!({ "role": role, "content": content });
            if role == "assistant" {
                append_pending_reasoning(pending_reasoning, response_message_reasoning_text(item));
                attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
                *last_assistant_index = Some(messages.len());
            } else {
                attach_pending_reasoning_to_previous_assistant(
                    messages,
                    *last_assistant_index,
                    pending_reasoning,
                );
                *last_assistant_index = None;
            }
            messages.push(message);
        }
        Some("function_call_output")
        | Some("custom_tool_call_output")
        | Some("tool_search_output") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            let output = object
                .get("output")
                .or_else(|| object.get("content"))
                .unwrap_or(item);
            let (content, media) = tool_output_content_and_media(output);
            let mut message = json!({ "role": "tool", "content": content });
            if let Some(call_id) = object.get("call_id").and_then(Value::as_str) {
                message["tool_call_id"] = Value::String(call_id.to_string());
            }
            messages.push(message);
            pending_tool_media.extend(media);
        }
        Some("input_text") | Some("output_text") => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            flush_pending_tool_media(messages, pending_tool_media);
            attach_pending_reasoning_to_previous_assistant(
                messages,
                *last_assistant_index,
                pending_reasoning,
            );
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                messages.push(json!({ "role": "user", "content": text }));
                *last_assistant_index = None;
            }
        }
        _ => {
            flush_pending_tool_calls(
                messages,
                pending_tool_calls,
                pending_reasoning,
                last_assistant_index,
            );
            flush_pending_tool_media(messages, pending_tool_media);
        }
    }
}

fn flush_pending_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Option<String>,
    last_assistant_index: &mut Option<usize>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }
    let mut message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    attach_pending_reasoning_to_assistant(&mut message, pending_reasoning);
    *last_assistant_index = Some(messages.len());
    messages.push(message);
}

fn response_reasoning_item_text(value: &Value) -> Option<String> {
    for field in ["reasoning_content", "content", "text", "summary"] {
        if let Some(text) = value.get(field).and_then(reasoning_text) {
            return Some(text);
        }
    }
    None
}

fn response_message_reasoning_text(value: &Value) -> Option<String> {
    for field in ["reasoning_content", "reasoning", "reasoning_details"] {
        if let Some(text) = value.get(field).and_then(reasoning_text) {
            return Some(text);
        }
    }
    None
}

fn reasoning_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Array(items) => {
            let text = items
                .iter()
                .filter_map(reasoning_text)
                .collect::<Vec<_>>()
                .join("\n\n");
            (!text.is_empty()).then_some(text)
        }
        Value::Object(object) => {
            for field in ["text", "content", "summary", "summary_text", "parts"] {
                if let Some(text) = object.get(field).and_then(reasoning_text) {
                    return Some(text);
                }
            }
            None
        }
        _ => None,
    }
}

fn append_pending_reasoning(pending: &mut Option<String>, reasoning: Option<String>) {
    let Some(reasoning) = reasoning
        .as_deref()
        .map(str::trim)
        .filter(|reasoning| !reasoning.is_empty())
    else {
        return;
    };
    match pending {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => *pending = Some(reasoning.to_string()),
    }
}

fn attach_pending_reasoning_to_assistant(
    message: &mut Value,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    if let Some(object) = message.as_object_mut() {
        append_reasoning_content(object, &reasoning);
    }
}

fn attach_pending_reasoning_to_previous_assistant(
    messages: &mut [Value],
    last_assistant_index: Option<usize>,
    pending_reasoning: &mut Option<String>,
) {
    let Some(reasoning) = pending_reasoning.take() else {
        return;
    };
    let Some(message) = last_assistant_index.and_then(|index| messages.get_mut(index)) else {
        return;
    };
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    if let Some(object) = message.as_object_mut() {
        append_reasoning_content(object, &reasoning);
    }
}

fn append_reasoning_content(object: &mut serde_json::Map<String, Value>, reasoning: &str) {
    let reasoning = reasoning.trim();
    if reasoning.is_empty() {
        return;
    }
    match object.get_mut("reasoning_content") {
        Some(Value::String(existing)) if !existing.trim().is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(reasoning);
        }
        _ => {
            object.insert(
                "reasoning_content".to_string(),
                Value::String(reasoning.to_string()),
            );
        }
    }
}

fn flush_pending_tool_media(messages: &mut Vec<Value>, pending_tool_media: &mut Vec<Value>) {
    if pending_tool_media.is_empty() {
        return;
    }
    let mut content = vec![json!({
        "type": "text",
        "text": "Images returned by tool calls are attached below."
    })];
    content.append(pending_tool_media);
    messages.push(json!({ "role": "user", "content": content }));
}

const TOOL_RESULT_IMAGE_MARKER: &str = "[image attached separately]";
const WHOLE_IMAGE_DATA_URL_MIN_BYTES: usize = 8 * 1024;
const BASE64ISH_MIN_BYTES: usize = 16 * 1024;
const MAX_TOOL_MEDIA_DEPTH: usize = 32;

fn tool_output_content_and_media(value: &Value) -> (String, Vec<Value>) {
    let mut media = Vec::new();
    let mut sanitized = sanitize_tool_output_media(value, &mut media, 0);
    if media.is_empty() {
        return (json_value_string(value), media);
    }
    clamp_residual_tool_media_payloads(&mut sanitized);
    (json_value_string(&sanitized), media)
}

fn sanitize_tool_output_media(value: &Value, media: &mut Vec<Value>, depth: usize) -> Value {
    if depth > MAX_TOOL_MEDIA_DEPTH {
        return value.clone();
    }
    match value {
        Value::String(text) => {
            if let Some(part) = whole_string_tool_image(text) {
                push_tool_image(media, part);
                Value::String(TOOL_RESULT_IMAGE_MARKER.to_string())
            } else if matches!(text.trim().chars().next(), Some('{') | Some('[')) {
                let before = media.len();
                let Some(parsed) = serde_json::from_str::<Value>(text).ok() else {
                    return value.clone();
                };
                let mut sanitized = sanitize_tool_output_media(&parsed, media, depth + 1);
                if media.len() == before {
                    value.clone()
                } else {
                    clamp_residual_tool_media_payloads(&mut sanitized);
                    Value::String(
                        serde_json::to_string(&sanitized).unwrap_or_else(|_| {
                            "[tool output media attached separately]".to_string()
                        }),
                    )
                }
            } else {
                value.clone()
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_tool_output_media(item, media, depth + 1))
                .collect(),
        ),
        Value::Object(object) => {
            if let Some(part) = structured_tool_image(value) {
                push_tool_image(media, part);
                return json!({
                    "type": "text",
                    "text": TOOL_RESULT_IMAGE_MARKER
                });
            }
            let mut sanitized = object.clone();
            if let Some(content) = sanitized.get_mut("content") {
                *content = sanitize_tool_output_media(content, media, depth + 1);
            }
            Value::Object(sanitized)
        }
        _ => value.clone(),
    }
}

fn whole_string_tool_image(value: &str) -> Option<Value> {
    let value = value.trim();
    if value.len() < WHOLE_IMAGE_DATA_URL_MIN_BYTES || !is_image_base64_data_url(value) {
        return None;
    }
    Some(chat_image_part(value, None))
}

fn structured_tool_image(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let image_type = object.get("type").and_then(Value::as_str);
    match image_type {
        Some("input_image" | "output_image" | "image_url") => {
            let image_url = object.get("image_url").or_else(|| object.get("imageUrl"))?;
            let (url, nested_detail) = image_url_value(image_url)?;
            let detail = object.get("detail").cloned().or(nested_detail);
            supported_tool_image_url(&url).then(|| chat_image_part(&url, detail))
        }
        Some("image") => typed_tool_image(object),
        None => {
            let image_url = object.get("image_url").or_else(|| object.get("imageUrl"))?;
            let (url, nested_detail) = image_url_value(image_url)?;
            is_image_base64_data_url(&url)
                .then(|| chat_image_part(&url, object.get("detail").cloned().or(nested_detail)))
        }
        _ => None,
    }
}

fn typed_tool_image(object: &serde_json::Map<String, Value>) -> Option<Value> {
    if let Some(source) = object.get("source").and_then(Value::as_object) {
        let mime_type = source
            .get("media_type")
            .or_else(|| source.get("mime_type"))
            .or_else(|| source.get("mimeType"))
            .and_then(Value::as_str)
            .unwrap_or("image/png");
        if !mime_type
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
        {
            return None;
        }
        if let Some(url) = source
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| supported_tool_image_url(url))
        {
            return Some(chat_image_part(url, object.get("detail").cloned()));
        }
        if let Some(data) = source.get("data").and_then(Value::as_str) {
            let url = if is_image_base64_data_url(data) {
                data.to_string()
            } else {
                format!("data:{mime_type};base64,{data}")
            };
            return Some(chat_image_part(&url, object.get("detail").cloned()));
        }
    }

    let mime_type = object
        .get("mimeType")
        .or_else(|| object.get("mime_type"))
        .and_then(Value::as_str)?;
    if !mime_type
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
    {
        return None;
    }
    let data = object.get("data").and_then(Value::as_str)?;
    let url = if is_image_base64_data_url(data) {
        data.to_string()
    } else {
        format!("data:{mime_type};base64,{data}")
    };
    Some(chat_image_part(&url, object.get("detail").cloned()))
}

fn image_url_value(value: &Value) -> Option<(String, Option<Value>)> {
    match value {
        Value::String(url) if !url.trim().is_empty() => Some((url.trim().to_string(), None)),
        Value::Object(object) => object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .map(|url| (url.trim().to_string(), object.get("detail").cloned())),
        _ => None,
    }
}

fn chat_image_part(url: &str, detail: Option<Value>) -> Value {
    let mut image_url = serde_json::Map::new();
    image_url.insert("url".to_string(), Value::String(url.to_string()));
    if let Some(detail) = detail {
        image_url.insert("detail".to_string(), detail);
    }
    json!({
        "type": "image_url",
        "image_url": image_url
    })
}

fn supported_tool_image_url(value: &str) -> bool {
    is_image_base64_data_url(value)
        || value
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || value
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
}

fn is_image_base64_data_url(value: &str) -> bool {
    let Some(comma_index) = value.find(',') else {
        return false;
    };
    let header = value[..comma_index].to_ascii_lowercase();
    header.starts_with("data:image/") && header.ends_with(";base64")
}

fn push_tool_image(media: &mut Vec<Value>, part: Value) {
    let url = part.pointer("/image_url/url").and_then(Value::as_str);
    let duplicate = media
        .iter()
        .any(|existing| existing.pointer("/image_url/url").and_then(Value::as_str) == url);
    if !duplicate {
        media.push(part);
    }
}

fn clamp_residual_tool_media_payloads(value: &mut Value) {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            let is_large_data_url = trimmed.len() >= WHOLE_IMAGE_DATA_URL_MIN_BYTES
                && trimmed
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"));
            let is_large_base64 = trimmed.len() >= BASE64ISH_MIN_BYTES
                && trimmed.bytes().all(|byte| {
                    matches!(
                        byte,
                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'+' | b'/' | b'='
                    )
                });
            if is_large_data_url || is_large_base64 {
                let byte_len = text.len();
                *text = format!("[omitted {byte_len} bytes of tool media]");
            }
        }
        Value::Array(items) => {
            for item in items {
                clamp_residual_tool_media_payloads(item);
            }
        }
        Value::Object(object) => {
            for item in object.values_mut() {
                clamp_residual_tool_media_payloads(item);
            }
        }
        _ => {}
    }
}

fn response_call_id(object: &serde_json::Map<String, Value>) -> String {
    object
        .get("call_id")
        .or_else(|| object.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn message_content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let text = parts
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .or_else(|| part.get("input_text"))
                        .or_else(|| part.get("output_text"))
                        .and_then(value_text)
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(text)
        }
        Value::Object(_) => value
            .get("text")
            .or_else(|| value.get("input_text"))
            .or_else(|| value.get("output_text"))
            .and_then(value_text),
        _ => None,
    }
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn json_value_string(value: &Value) -> String {
    value_text(value)
        .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_else(|_| String::new()))
}

fn json_argument_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(arguments)) => arguments.clone(),
        Some(arguments) => serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string()),
        None => "{}".to_string(),
    }
}

fn response_tool_name(tool: &Value) -> Option<String> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
}

fn response_function_tool_to_chat_tool(tool: &Value, chat_name: &str) -> Option<Value> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    if let Some(function) = tool.get("function").and_then(Value::as_object) {
        let mut function = function.clone();
        function.insert("name".to_string(), Value::String(chat_name.to_string()));
        normalize_chat_function_parameters(&mut function);
        return Some(json!({ "type": "function", "function": function }));
    }
    let mut function = json!({
        "name": chat_name,
        "description": tool.get("description").cloned().unwrap_or(Value::Null),
        "parameters": tool
            .get("parameters")
            .or_else(|| tool.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }))
    });
    if let Some(strict) = tool.get("strict") {
        function["strict"] = strict.clone();
    }
    if let Some(function) = function.as_object_mut() {
        normalize_chat_function_parameters(function);
    }
    Some(json!({ "type": "function", "function": function }))
}

fn normalize_chat_function_parameters(function: &mut serde_json::Map<String, Value>) {
    let parameters = function
        .entry("parameters".to_string())
        .or_insert_with(|| json!({ "type": "object", "properties": {} }));
    remove_null_schema_required(parameters);
    let Some(parameters) = parameters.as_object_mut() else {
        *parameters = json!({ "type": "object", "properties": {} });
        return;
    };
    if parameters.get("type").and_then(Value::as_str) != Some("object") {
        parameters.insert("type".to_string(), Value::String("object".to_string()));
    }
}

fn remove_null_schema_required(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if object.get("required").is_some_and(Value::is_null) {
        object.remove("required");
    }
    if object.get("encrypted") == Some(&Value::Bool(true)) {
        object.remove("encrypted");
    }
    // Traverse schema locations only; defaults/examples may contain literal data
    // named `required` and must be preserved.
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
    ] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                remove_null_schema_required(child);
            }
        }
    }
    for key in [
        "items",
        "additionalProperties",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
        "unevaluatedProperties",
    ] {
        if let Some(child) = object.get_mut(key) {
            if let Some(children) = child.as_array_mut() {
                for child in children {
                    remove_null_schema_required(child);
                }
            } else {
                remove_null_schema_required(child);
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(children) = object.get_mut(key).and_then(Value::as_array_mut) {
            for child in children {
                remove_null_schema_required(child);
            }
        }
    }
}

fn response_tool_choice_to_chat(tool_choice: &Value, context: &ChatToolContext) -> Value {
    let Some(object) = tool_choice.as_object() else {
        return tool_choice.clone();
    };
    match object.get("type").and_then(Value::as_str) {
        Some("function") => {
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let namespace = object.get("namespace").and_then(Value::as_str);
            json!({
                "type": "function",
                "function": {
                    "name": context.chat_name_for_response_function(name, namespace)
                }
            })
        }
        Some("custom") => json!({
            "type": "function",
            "function": {
                "name": object.get("name").and_then(Value::as_str).unwrap_or_default()
            }
        }),
        Some("tool_search") => json!({
            "type": "function",
            "function": { "name": TOOL_SEARCH_PROXY_NAME }
        }),
        _ => tool_choice.clone(),
    }
}

fn collect_tool_search_output_tools(value: &Value, context: &mut ChatToolContext) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_tool_search_output_tools(item, context);
            }
        }
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("tool_search_output") {
                if let Some(tools) = object.get("tools").and_then(Value::as_array) {
                    for tool in tools {
                        context.add_response_tool(tool);
                    }
                }
            }
            for child in object.values() {
                collect_tool_search_output_tools(child, context);
            }
        }
        _ => {}
    }
}

fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    let full_name = format!("{namespace}__{name}");
    if full_name.len() <= CHAT_TOOL_NAME_MAX_LEN {
        return full_name;
    }
    let hash = stable_short_hash(&full_name);
    let suffix = format!("__{hash:08x}");
    let max_prefix_len = CHAT_TOOL_NAME_MAX_LEN.saturating_sub(suffix.len());
    let prefix = full_name
        .chars()
        .scan(0usize, |bytes, character| {
            let next = *bytes + character.len_utf8();
            (next <= max_prefix_len).then(|| {
                *bytes = next;
                character
            })
        })
        .collect::<String>();
    format!("{prefix}{suffix}")
}

fn stable_short_hash(value: &str) -> u32 {
    value.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

fn chat_json_to_responses_json(value: Value, tool_context: &ChatToolContext) -> Value {
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());
    let message = choice.and_then(|choice| choice.get("message"));
    let text = message
        .and_then(|message| message.get("content"))
        .and_then(message_content_text)
        .unwrap_or_default();
    let response_id = value
        .get("id")
        .and_then(Value::as_str)
        .map(response_id_from_chat_id)
        .unwrap_or_else(|| stable_chat_response_id(&value));
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let created_at = value
        .get("created")
        .and_then(Value::as_i64)
        .unwrap_or_else(unix_now);
    let usage = chat_usage_to_responses_usage(value.get("usage"));
    let annotations = message
        .and_then(|message| message.get("annotations"))
        .filter(|annotations| annotations.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut output = Vec::new();
    if !text.is_empty() {
        output.push(json!({
            "id": message_id_from_response_id(&response_id),
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": text,
                "annotations": annotations
            }]
        }));
    }
    if let Some(tool_calls) = message
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
    {
        output.extend(
            tool_calls
                .iter()
                .enumerate()
                .filter_map(|(index, tool_call)| {
                    chat_tool_call_to_response_item(tool_call, index, tool_context)
                }),
        );
    }
    let reasoning_only =
        output.is_empty() && message.is_some_and(|v| response_message_reasoning_text(v).is_some());
    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": model,
        "output": output,
        "usage": usage
    });
    if reasoning_only {
        if choice
            .and_then(|v| v.get("finish_reason"))
            .and_then(Value::as_str)
            == Some("length")
        {
            response["status"] = json!("incomplete");
            response["incomplete_details"] = json!({"reason":"max_output_tokens"});
        } else {
            response["status"] = json!("failed");
            response["error"] = json!({"code":"upstream_empty_response","message":"上游仅返回推理，没有最终回答或工具调用"});
        }
    }
    response
}

fn store_non_stream_chat_history(
    provider_id: &str,
    converted: &Value,
    chat_response: &Value,
    tool_context: &ChatToolContext,
    request_messages: &[Value],
    persistent: Option<&ApiServiceStore>,
) {
    let Some(response_id) = converted.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(message) = chat_response
        .pointer("/choices/0/message")
        .filter(|message| message.is_object())
    else {
        return;
    };
    let mut messages = request_messages.to_vec();
    messages.push(message.clone());
    store_chat_history(
        provider_id,
        response_id,
        ChatHistoryEntry {
            messages,
            tool_context: tool_context.clone(),
        },
        persistent,
    );
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    tool_context: &ChatToolContext,
) -> Option<Value> {
    let function = tool_call.get("function")?;
    let chat_name = function.get("name").and_then(Value::as_str)?;
    if chat_name.is_empty() {
        return None;
    }
    let call_id = tool_call
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("call_{index}"));
    let arguments = json_argument_string(function.get("arguments"));
    Some(response_tool_call_item(
        &call_id,
        chat_name,
        &arguments,
        "completed",
        tool_context,
    ))
}

fn response_tool_call_item(
    call_id: &str,
    chat_name: &str,
    arguments: &str,
    status: &str,
    tool_context: &ChatToolContext,
) -> Value {
    match tool_context.lookup(chat_name) {
        Some(spec) if spec.kind == ChatToolKind::ToolSearch => json!({
            "type": "tool_search_call",
            "call_id": call_id,
            "status": status,
            "execution": "client",
            "arguments": parse_tool_arguments_object(arguments)
        }),
        Some(spec) if spec.kind == ChatToolKind::Custom => json!({
            "id": format!("ctc_{call_id}"),
            "type": "custom_tool_call",
            "status": status,
            "call_id": call_id,
            "name": spec.name,
            "input": custom_tool_input(arguments)
        }),
        Some(spec) => {
            let mut item = json!({
                "id": format!("fc_{call_id}"),
                "type": "function_call",
                "status": status,
                "call_id": call_id,
                "name": spec.name,
                "arguments": arguments
            });
            if let Some(namespace) = spec.namespace.as_ref() {
                item["namespace"] = Value::String(namespace.clone());
            }
            item
        }
        None => json!({
            "id": format!("fc_{call_id}"),
            "type": "function_call",
            "status": status,
            "call_id": call_id,
            "name": chat_name,
            "arguments": arguments
        }),
    }
}

fn custom_tool_input(arguments: &str) -> String {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .and_then(|value| {
            value
                .get(CUSTOM_TOOL_INPUT_FIELD)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| arguments.to_string())
}

fn parse_tool_arguments_object(arguments: &str) -> Value {
    serde_json::from_str::<Value>(arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "query": arguments }))
}

fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage else {
        return Value::Null;
    };
    let input = usage
        .get("prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(input + output);
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.get("cached_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .or_else(|| usage.get("cache_write_input_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut response_usage = json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": total
    });
    if cached > 0 {
        response_usage["input_tokens_details"] = json!({"cached_tokens": cached});
    }
    if cache_creation > 0 {
        response_usage["cache_creation_input_tokens"] = json!(cache_creation);
    }
    response_usage
}

pub(crate) type ResponseByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send + 'static>>;

fn chat_sse_to_responses_stream(
    upstream: impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static,
    state: ChatSseTransformState,
) -> ResponseByteStream {
    let upstream = Box::pin(upstream);
    Box::pin(stream::unfold(
        (state, upstream),
        |(mut state, mut upstream)| async move {
            loop {
                if let Some(bytes) = state.take_pending() {
                    return Some((Ok(bytes), (state, upstream)));
                }
                if state.stop_upstream {
                    return None;
                }
                match upstream.next().await {
                    Some(Ok(chunk)) => {
                        state.push_chunk(&chunk);
                    }
                    Some(Err(error)) => {
                        state.fail_incomplete_with_message(&format!("上游流读取失败: {error}"));
                        if let Some(bytes) = state.take_pending() {
                            return Some((Ok(bytes), (state, upstream)));
                        }
                        return None;
                    }
                    None => {
                        state.finish_stream();
                        if let Some(bytes) = state.take_pending() {
                            return Some((Ok(bytes), (state, upstream)));
                        }
                        return None;
                    }
                }
            }
        },
    ))
}

#[derive(Debug)]
struct ChatSseTransformState {
    buffer: Vec<u8>,
    pending: VecDeque<Bytes>,
    pending_bytes: usize,
    max_frame_bytes: usize,
    max_pending_bytes: usize,
    max_retained_output_bytes: usize,
    retained_output_bytes: usize,
    pending_overflowed: bool,
    stop_upstream: bool,
    response_id: String,
    model: String,
    created_at: i64,
    text: String,
    started: bool,
    completed: bool,
    saw_terminal_signal: bool,
    saw_reasoning: bool,
    finish_reason: Option<String>,
    first_response_recorded: bool,
    started_at: Instant,
    latest_usage: Value,
    provider_id: String,
    observer: Option<(ConfigStore, ApiServiceStore, String)>,
    tool_context: ChatToolContext,
    chat_messages: Vec<Value>,
    tools: BTreeMap<usize, ChatToolCallState>,
}

#[derive(Debug, Clone, Default)]
struct ChatToolCallState {
    call_id: String,
    name: String,
    arguments: String,
}

impl Default for ChatSseTransformState {
    fn default() -> Self {
        Self::new(
            "test-provider".to_string(),
            ChatToolContext::default(),
            Vec::new(),
        )
    }
}

impl ChatSseTransformState {
    fn new(provider_id: String, tool_context: ChatToolContext, chat_messages: Vec<Value>) -> Self {
        Self {
            buffer: Vec::new(),
            pending: VecDeque::new(),
            pending_bytes: 0,
            max_frame_bytes: MAX_CHAT_SSE_FRAME_BYTES,
            max_pending_bytes: MAX_CHAT_SSE_PENDING_OUTPUT_BYTES,
            max_retained_output_bytes: MAX_CHAT_SSE_RETAINED_OUTPUT_BYTES,
            retained_output_bytes: 0,
            pending_overflowed: false,
            stop_upstream: false,
            response_id: "resp_codex_companion".to_string(),
            model: String::new(),
            created_at: unix_now(),
            text: String::new(),
            started: false,
            completed: false,
            saw_terminal_signal: false,
            saw_reasoning: false,
            finish_reason: None,
            first_response_recorded: false,
            started_at: Instant::now(),
            latest_usage: Value::Null,
            provider_id,
            observer: None,
            tool_context,
            chat_messages,
            tools: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    fn with_frame_limit(mut self, max_frame_bytes: usize) -> Self {
        self.max_frame_bytes = max_frame_bytes;
        self
    }

    #[cfg(test)]
    fn with_retained_output_limit(mut self, max_retained_output_bytes: usize) -> Self {
        self.max_retained_output_bytes = max_retained_output_bytes;
        self
    }

    #[cfg(test)]
    fn with_pending_limit(mut self, max_pending_bytes: usize) -> Self {
        self.max_pending_bytes = max_pending_bytes;
        self
    }

    fn with_observer(mut self, store: ConfigStore, request_id: String) -> Self {
        let api_service = ApiServiceStore::from_config_store(&store);
        self.observer = Some((store, api_service, request_id));
        self
    }

    fn push_chunk(&mut self, chunk: &[u8]) {
        if self.stop_upstream {
            return;
        }
        let mut remaining = chunk;
        while !remaining.is_empty() && !self.stop_upstream {
            let available = self.max_frame_bytes.saturating_sub(self.buffer.len());
            if available == 0 {
                self.fail_oversized_frame();
                return;
            }
            let take = available.min(remaining.len());
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            self.process_buffered_blocks(false);
        }
    }

    fn process_buffered_blocks(&mut self, end_of_stream: bool) {
        while let Some(boundary) = next_sse_block_boundary(&self.buffer, end_of_stream) {
            if sse_frame_limit_reached(boundary.block_end, self.max_frame_bytes) {
                self.fail_oversized_frame();
                return;
            }
            let block = String::from_utf8_lossy(&self.buffer[..boundary.block_end]).into_owned();
            self.buffer.drain(..boundary.drain_len);
            self.process_block(&block);
        }
        if sse_frame_limit_reached(self.buffer.len(), self.max_frame_bytes) {
            self.fail_oversized_frame();
        }
    }

    fn process_block(&mut self, block: &str) {
        if self.completed {
            return;
        }
        let data = block
            .split(['\r', '\n'])
            .filter_map(|line| {
                line.strip_prefix("data:")
                    .map(str::trim_start)
                    .filter(|line| !line.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            return;
        }
        if data.trim() == "[DONE]" {
            self.saw_terminal_signal = true;
            self.finish();
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            return;
        };
        if let Some(id) = value.get("id").and_then(Value::as_str) {
            self.response_id = response_id_from_chat_id(id);
        }
        if let Some(model) = value.get("model").and_then(Value::as_str) {
            self.model = model.to_string();
        }
        if let Some(created) = value.get("created").and_then(Value::as_i64) {
            self.created_at = created;
        }
        if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
            self.latest_usage = chat_usage_to_responses_usage(Some(usage));
        }
        let choice = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        if let Some(reason) = choice
            .and_then(|choice| choice.get("finish_reason"))
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            self.saw_terminal_signal = true;
            self.finish_reason = Some(reason.to_owned());
        }
        if let Some(delta) = choice.and_then(|choice| choice.get("delta")) {
            if response_message_reasoning_text(delta).is_some() {
                self.saw_reasoning = true;
                self.record_first_response();
            }
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    self.record_first_response();
                    if !self.ensure_started() || !self.reserve_retained_output_bytes(text.len()) {
                        return;
                    }
                    self.text.push_str(text);
                    if !self.emit(json!({
                        "type": "response.output_text.delta",
                        "output_index": 0,
                        "content_index": 0,
                        "delta": text
                    })) {
                        return;
                    }
                }
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                if !tool_calls.is_empty() {
                    self.record_first_response();
                }
                for tool_call in tool_calls {
                    if !self.append_tool_call_delta(tool_call) {
                        return;
                    }
                }
            }
        }
    }

    fn record_first_response(&mut self) {
        if self.first_response_recorded {
            return;
        }
        self.first_response_recorded = true;
        if let Some((_, api_service, request_id)) = self.observer.as_ref() {
            let _ = api_service.record_first_response(
                request_id,
                self.started_at
                    .elapsed()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX),
            );
        }
    }

    fn finish_stream(&mut self) {
        if self.stop_upstream {
            return;
        }
        self.process_buffered_blocks(true);
        if self.stop_upstream {
            return;
        }
        if !self.buffer.is_empty() {
            let block = String::from_utf8_lossy(&self.buffer).into_owned();
            self.buffer.clear();
            self.process_block(&block);
        }
        if self.completed {
            return;
        }
        if self.saw_terminal_signal {
            self.finish();
        } else {
            self.fail_incomplete();
        }
    }

    fn fail_incomplete(&mut self) {
        self.fail_incomplete_with_message("上游流在完成事件前中断");
    }

    fn fail_oversized_frame(&mut self) {
        self.buffer.clear();
        self.stop_upstream = true;
        self.fail_incomplete_with_message(&format!(
            "上游 SSE 单帧达到 {} 本地转换上限",
            display_byte_limit(self.max_frame_bytes)
        ));
    }

    fn fail_retained_output_limit(&mut self) {
        self.buffer.clear();
        self.stop_upstream = true;
        self.clear_retained_output();
        self.fail_incomplete_with_message(&format!(
            "上游 Chat Completions 输出达到 {} 本地转换上限",
            display_byte_limit(self.max_retained_output_bytes)
        ));
    }

    fn fail_incomplete_with_message(&mut self, detail: &str) {
        if self.completed {
            return;
        }
        if !self.ensure_started() {
            return;
        }
        self.completed = true;
        let mut response = self.response_object("failed");
        response["error"] = json!({
            "code": "upstream_stream_incomplete",
            "message": detail
        });
        if !self.emit(json!({
            "type": "response.failed",
            "response": response
        })) {
            return;
        }
        if let Some((store, api_service, request_id)) = self.observer.as_ref() {
            let message = format!("[{request_id}] upstream_stream_incomplete: {detail}");
            let failure = classify_failure(None, &message);
            crate::events::update_health(store, &self.provider_id, |health| {
                mark_failure(health, &failure, message.clone())
            });
            crate::events::append_event(store, "error", Some(self.provider_id.clone()), message);
            let _ = api_service.record_stream_outcome(
                request_id,
                "failed",
                Some("upstream_stream_incomplete"),
            );
        }
    }

    fn append_tool_call_delta(&mut self, tool_call: &Value) -> bool {
        let index = tool_call
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .unwrap_or(self.tools.len());
        let call_id = tool_call
            .get("id")
            .and_then(Value::as_str)
            .filter(|call_id| !call_id.is_empty());
        let function = tool_call.get("function");
        let name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let arguments = function
            .and_then(|function| function.get("arguments"))
            .and_then(Value::as_str);

        if call_id.is_none() && name.is_none() && arguments.is_none() {
            return true;
        }
        let existing = self.tools.get(&index);
        let existing = existing.cloned().unwrap_or_default();
        let next_call_id_len = call_id.map_or(existing.call_id.len(), str::len);
        let next_name_len = name.map_or(existing.name.len(), str::len);
        let Some(next_arguments_len) = existing
            .arguments
            .len()
            .checked_add(arguments.map_or(0, str::len))
        else {
            self.fail_retained_output_limit();
            return false;
        };
        let previous_bytes = existing
            .call_id
            .len()
            .saturating_add(existing.name.len())
            .saturating_add(existing.arguments.len());
        let next_bytes = next_call_id_len
            .saturating_add(next_name_len)
            .saturating_add(next_arguments_len);
        let Some(retained_output_bytes) = self
            .retained_output_bytes
            .saturating_sub(previous_bytes)
            .checked_add(next_bytes)
        else {
            self.fail_retained_output_limit();
            return false;
        };
        if retained_output_bytes > self.max_retained_output_bytes {
            self.fail_retained_output_limit();
            return false;
        }

        let state = self.tools.entry(index).or_default();
        if let Some(call_id) = call_id {
            state.call_id = call_id.to_string();
        }
        if let Some(name) = name {
            state.name = name.to_string();
        }
        if let Some(arguments) = arguments {
            state.arguments.push_str(arguments);
        }
        self.retained_output_bytes = retained_output_bytes;
        true
    }

    fn reserve_retained_output_bytes(&mut self, additional_bytes: usize) -> bool {
        let Some(retained_output_bytes) = self.retained_output_bytes.checked_add(additional_bytes)
        else {
            self.fail_retained_output_limit();
            return false;
        };
        if retained_output_bytes > self.max_retained_output_bytes {
            self.fail_retained_output_limit();
            return false;
        }
        self.retained_output_bytes = retained_output_bytes;
        true
    }

    fn clear_retained_output(&mut self) {
        self.text = String::new();
        self.tools.clear();
        self.retained_output_bytes = 0;
    }

    fn ensure_started(&mut self) -> bool {
        if self.started {
            return !self.completed;
        }
        if self.response_id == "resp_codex_companion" {
            self.response_id = stable_response_id(&json!({
                "provider": self.provider_id,
                "model": self.model,
                "messages": self.chat_messages,
            }));
        }
        self.started = true;
        if !self.emit(json!({
            "type": "response.created",
            "response": self.response_object("in_progress")
        })) {
            return false;
        }
        if !self.emit(json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": self.message_item(false)
        })) {
            return false;
        }
        self.emit(json!({
            "type": "response.content_part.added",
            "output_index": 0,
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": "",
                "annotations": []
            }
        }))
    }

    fn finish(&mut self) {
        if self.completed {
            return;
        }
        if self.saw_reasoning
            && self.text.is_empty()
            && self.tools.values().all(|tool| tool.name.is_empty())
        {
            if self.finish_reason.as_deref() == Some("length") {
                if !self.ensure_started() {
                    return;
                }
                let mut response = self.response_object("incomplete");
                response["incomplete_details"] = json!({"reason":"max_output_tokens"});
                self.emit(json!({"type":"response.incomplete","response":response}));
                self.completed = true;
                self.stop_upstream = true;
                if let Some((_, api_service, request_id)) = self.observer.as_ref() {
                    let _ = api_service.record_stream_outcome(
                        request_id,
                        "failed",
                        Some("max_output_tokens"),
                    );
                }
            } else {
                self.fail_incomplete_with_message("上游仅返回推理，没有最终回答或工具调用");
            }
            return;
        }
        if !self.ensure_started() {
            return;
        }
        if !self.emit(json!({
            "type": "response.output_text.done",
            "output_index": 0,
            "content_index": 0,
            "text": self.text
        })) {
            return;
        }
        if !self.emit(json!({
            "type": "response.content_part.done",
            "output_index": 0,
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": self.text,
                "annotations": []
            }
        })) {
            return;
        }
        if !self.emit(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": self.message_item(true)
        })) {
            return;
        }
        if !self.emit_completed_tools() {
            return;
        }
        if !self.emit(json!({
            "type": "response.completed",
            "response": self.response_object("completed")
        })) {
            return;
        }
        self.completed = true;
        self.stop_upstream = true;
        self.store_history();
        if let Some((_, api_service, request_id)) = self.observer.as_ref() {
            let _ = api_service.record_stream_outcome(request_id, "succeeded", None);
        }
    }

    fn store_history(&self) {
        let mut messages = self.chat_messages.clone();
        let tool_calls = self
            .tools
            .iter()
            .filter_map(|(index, state)| {
                if state.name.trim().is_empty() {
                    return None;
                }
                Some(json!({
                    "id": if state.call_id.is_empty() {
                        format!("call_{index}")
                    } else {
                        state.call_id.clone()
                    },
                    "type": "function",
                    "function": {
                        "name": state.name,
                        "arguments": state.arguments
                    }
                }))
            })
            .collect::<Vec<_>>();
        let content = (!self.text.is_empty()).then(|| Value::String(self.text.clone()));
        let mut assistant = json!({
            "role": "assistant",
            "content": content.unwrap_or(Value::Null)
        });
        if !tool_calls.is_empty() {
            assistant["tool_calls"] = Value::Array(tool_calls);
        }
        messages.push(assistant);
        store_chat_history(
            &self.provider_id,
            &self.response_id,
            ChatHistoryEntry {
                messages,
                tool_context: self.tool_context.clone(),
            },
            self.observer
                .as_ref()
                .map(|(_, api_service, _)| api_service),
        );
    }

    fn emit_completed_tools(&mut self) -> bool {
        let tools = self
            .tools
            .iter()
            .filter(|(_, state)| !state.name.trim().is_empty())
            .map(|(index, state)| (*index, state.clone()))
            .collect::<Vec<_>>();
        for (position, (chat_index, state)) in tools.into_iter().enumerate() {
            let output_index = position + 1;
            let call_id = if state.call_id.is_empty() {
                format!("call_{chat_index}")
            } else {
                state.call_id
            };
            let pending_item = response_tool_call_item(
                &call_id,
                &state.name,
                "",
                "in_progress",
                &self.tool_context,
            );
            if !self.emit(json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": pending_item
            })) {
                return false;
            }

            let completed_item = response_tool_call_item(
                &call_id,
                &state.name,
                &state.arguments,
                "completed",
                &self.tool_context,
            );
            if self
                .tool_context
                .lookup(&state.name)
                .is_some_and(|spec| spec.kind == ChatToolKind::Custom)
            {
                let input = custom_tool_input(&state.arguments);
                if !input.is_empty()
                    && !self.emit(json!({
                        "type": "response.custom_tool_call_input.delta",
                        "item_id": format!("ctc_{call_id}"),
                        "output_index": output_index,
                        "delta": input
                    }))
                {
                    return false;
                }
                if !self.emit(json!({
                    "type": "response.custom_tool_call_input.done",
                    "item_id": format!("ctc_{call_id}"),
                    "output_index": output_index,
                    "input": custom_tool_input(&state.arguments)
                })) {
                    return false;
                }
            } else {
                if !self.emit(json!({
                    "type": "response.function_call_arguments.delta",
                    "item_id": format!("fc_{call_id}"),
                    "output_index": output_index,
                    "delta": state.arguments
                })) {
                    return false;
                }
                if !self.emit(json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": format!("fc_{call_id}"),
                    "output_index": output_index,
                    "arguments": state.arguments
                })) {
                    return false;
                }
            }
            if !self.emit(json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": completed_item
            })) {
                return false;
            }
        }
        true
    }

    fn take_pending(&mut self) -> Option<Bytes> {
        let bytes = self.pending.pop_front()?;
        self.pending_bytes = self.pending_bytes.saturating_sub(bytes.len());
        Some(bytes)
    }

    fn emit(&mut self, value: Value) -> bool {
        let bytes = Bytes::from(format!("data: {value}\n\n"));
        let Some(pending_bytes) = self.pending_bytes.checked_add(bytes.len()) else {
            self.fail_pending_output_limit();
            return false;
        };
        if pending_bytes > self.max_pending_bytes {
            self.fail_pending_output_limit();
            return false;
        }
        self.pending_bytes = pending_bytes;
        self.pending.push_back(bytes);
        true
    }

    fn fail_pending_output_limit(&mut self) {
        if self.pending_overflowed {
            return;
        }
        self.pending_overflowed = true;
        self.buffer.clear();
        self.stop_upstream = true;
        self.pending.clear();
        self.pending_bytes = 0;
        self.clear_retained_output();

        // Make the terminal failure deliverable even when the ordinary queue
        // limit is deliberately tiny in a test or has just been exhausted.
        let max_pending_bytes = self.max_pending_bytes;
        self.max_pending_bytes = usize::MAX;
        self.completed = false;
        self.fail_incomplete_with_message(&format!(
            "上游 Chat Completions 事件输出达到 {} 本地排队上限",
            display_byte_limit(max_pending_bytes)
        ));
        self.max_pending_bytes = max_pending_bytes;
    }

    fn response_object(&self, status: &str) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": if status == "completed" {
                Value::Array(self.completed_output_items())
            } else {
                json!([])
            },
            "usage": self.latest_usage
        })
    }

    fn completed_output_items(&self) -> Vec<Value> {
        let mut output = vec![self.message_item(true)];
        output.extend(self.tools.iter().filter_map(|(index, state)| {
            if state.name.trim().is_empty() {
                return None;
            }
            let call_id = if state.call_id.is_empty() {
                format!("call_{index}")
            } else {
                state.call_id.clone()
            };
            Some(response_tool_call_item(
                &call_id,
                &state.name,
                &state.arguments,
                "completed",
                &self.tool_context,
            ))
        }));
        output
    }

    fn message_item(&self, completed: bool) -> Value {
        json!({
            "id": message_id_from_response_id(&self.response_id),
            "type": "message",
            "status": if completed { "completed" } else { "in_progress" },
            "role": "assistant",
            "content": if completed {
                json!([{
                    "type": "output_text",
                    "text": self.text,
                    "annotations": []
                }])
            } else {
                json!([])
            }
        })
    }
}

fn message_id_from_response_id(response_id: &str) -> String {
    format!(
        "msg_{}_0",
        response_id.strip_prefix("resp_").unwrap_or(response_id)
    )
}

fn response_id_from_chat_id(id: &str) -> String {
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

fn stable_response_id(value: &Value) -> String {
    let serialized = serde_json::to_vec(value).unwrap_or_default();
    let digest = format!("{:x}", Sha256::digest(serialized));
    format!("resp_cc_{}", &digest[..24])
}

fn stable_chat_response_id(value: &Value) -> String {
    stable_response_id(&json!({
        "model": value.get("model"),
        "choices": value.get("choices"),
    }))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn text_response(status: StatusCode, text: impl Into<String>) -> Response {
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )
        .body(Body::from(text.into()))
        .expect("response")
}

pub(crate) fn upstream_url(provider: &ProviderConfig, uri: &Uri) -> String {
    if codex_companion_provider::chatgpt_plan::is_chatgpt_plan(provider) {
        return format!("https://api.openai.com{}", uri.path());
    }
    if provider_base_url_is_endpoint(&provider.base_url) {
        if uri.path().ends_with("/responses/compact") {
            let (endpoint, query) = provider
                .base_url
                .trim()
                .split_once('?')
                .map(|(endpoint, query)| (endpoint, Some(query)))
                .unwrap_or((provider.base_url.trim(), None));
            let endpoint = endpoint.trim_end_matches('/');
            if endpoint.ends_with("/responses") {
                let mut compact_endpoint = format!("{endpoint}/compact");
                if let Some(query) = query.filter(|query| !query.is_empty()) {
                    compact_endpoint.push('?');
                    compact_endpoint.push_str(query);
                }
                return compact_endpoint;
            }
        }
        return provider.base_url.trim().to_string();
    }

    let path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let (path, query) = path_and_query
        .split_once('?')
        .map(|(path, query)| (path, Some(query)))
        .unwrap_or((path_and_query, None));
    let upstream_path = if path == "/v1" {
        "/".to_string()
    } else {
        path.strip_prefix("/v1/")
            .map(|value| {
                let mut output = String::from("/");
                output.push_str(value);
                output
            })
            .unwrap_or_else(|| path.to_string())
    };
    let mut url = format!(
        "{}{}",
        provider.base_url.trim_end_matches('/'),
        upstream_path
    );
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_schema_removes_null_required_without_changing_literal_data() {
        let mut function = json!({"parameters":{"type":"object", "required":null,
            "properties":{"child":{"type":"object","required":null,"default":{"required":null}},
            "required":{"type":"string"}},"allOf":[{"required":["child"]}],
            "items":{"required":null},"examples":[{"required":null}]}});
        normalize_chat_function_parameters(function.as_object_mut().unwrap());
        let schema = &function["parameters"];
        assert!(schema.get("required").is_none());
        assert!(schema["properties"]["child"].get("required").is_none());
        assert!(schema["items"].get("required").is_none());
        assert_eq!(schema["allOf"][0]["required"], json!(["child"]));
        assert_eq!(schema["properties"]["required"]["type"], "string");
        assert_eq!(schema["examples"], json!([{"required":null}]));
        assert_eq!(
            schema["properties"]["child"]["default"],
            json!({"required":null})
        );
    }

    #[test]
    fn semantic_error_preserves_code_and_server_reset() {
        let moderation = semantic_failure_message(&json!({"type":"response.failed","response":{"error":{"code":"content_policy_violation","message":"request rejected"}}})).unwrap();
        assert!(codex_companion_health::is_content_moderation_failure(
            &moderation
        ));
        let quota = semantic_failure_message(&json!({"type":"response.failed","response":{"error":{"code":"usage_limit_reached","message":"wait","resets_in_seconds":7200}}})).unwrap();
        assert_eq!(
            codex_companion_health::failure_retry_after_seconds(&quota),
            Some(7200)
        );
        assert_eq!(
            classify_failure(None, &quota).kind,
            codex_companion_core::HealthFailureKind::QuotaExhausted
        );
    }
    use codex_companion_core::{
        default_refresh_interval_seconds, HealthFailureKind, ProviderAccountInfo, ProviderKind,
    };
    use std::collections::BTreeMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    #[tokio::test]
    async fn official_lite_request_reaches_upstream_with_serial_tools() {
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/backend-api/codex/responses",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers[CODEX_RESPONSES_LITE_HEADER], "true");
                assert_eq!(body["parallel_tool_calls"], false);
                assert_eq!(body["input"][0]["encrypted_content"], "opaque-fixture");
                Json(
                    json!({"id":"resp_fixture","object":"response","status":"completed","output":[{
                        "type":"function_call","id":"fc_fixture","call_id":"call_fixture",
                        "name":"collaboration-optimize__wait_agent","arguments":"{}"
                    }]}),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(temp.path().join("config.json"));
        let api_service = ApiServiceStore::from_config_store(&store);
        let mut provider = official_provider(&format!("http://{address}/backend-api/codex"));
        let auth_path = temp.path().join("pat.json");
        std::fs::write(&auth_path, r#"{"codex_companion_auth_mode":"pat","tokens":{"personal_access_token":"synthetic-fixture"}}"#).unwrap();
        provider.auth_ref = Some(format!("file:{}", auth_path.display()));
        let uri: Uri = "/v1/responses".parse().unwrap();
        for metadata in [false, true] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            let mut value = json!({"model":"gpt-6.1-sol","stream":true,"parallel_tool_calls":true,
                "tools":[{"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"wait_agent"}]}],
                "input":[{"type":"reasoning","encrypted_content":"opaque-fixture"}]});
            if metadata {
                value["client_metadata"] =
                    json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
            } else {
                headers.insert(
                    CODEX_RESPONSES_LITE_HEADER,
                    HeaderValue::from_static("true"),
                );
            }
            let response = send_upstream(
                &reqwest::Client::new(),
                &api_service,
                UpstreamRequest::new(
                    &provider,
                    &Method::POST,
                    &uri,
                    &headers,
                    Bytes::from(value.to_string()),
                    &upstream_url(&provider, &uri),
                ),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers.contains_key(header::CONTENT_LENGTH));
            let value: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
            assert_eq!(value["output"][0]["name"], "wait_agent");
            assert_eq!(value["output"][0]["namespace"], "collaboration");
        }
        server.abort();
    }

    #[tokio::test]
    async fn upstream_connection_error_has_a_user_facing_network_message() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let upstream = format!("http://{address}/v1/responses");
        let error = reqwest::Client::new()
            .post(&upstream)
            .send()
            .await
            .expect_err("closed port should reject the connection");

        let message = format_upstream_request_error(&error, &upstream);

        assert!(message.starts_with("上游网络连接失败"));
        assert!(message.contains("127.0.0.1"));
        assert!(!message.contains("error sending request"));
    }

    #[tokio::test]
    async fn official_401_preserves_refresh_failure_for_proxy_diagnostics() {
        use axum::{http::StatusCode, routing::any, Router};

        let app = Router::new().route(
            "/{*path}",
            any(|| async { (StatusCode::UNAUTHORIZED, "expired access token") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"tokens":{"access_token":"expired-access"}}"#,
        )
        .expect("auth");
        let mut provider = official_provider(&format!("http://{address}/backend-api/codex"));
        provider.auth_ref = Some(format!("file:{}", auth_path.display()));
        provider.account = Some(ProviderAccountInfo {
            account_id: Some("stale-workspace".to_string()),
            ..ProviderAccountInfo::default()
        });
        let store = codex_companion_core::ConfigStore::new(temp.path().join("config.json"));
        let api_service = ApiServiceStore::from_config_store(&store);
        let uri: Uri = "/v1/models".parse().expect("uri");

        let response = send_upstream(
            &reqwest::Client::new(),
            &api_service,
            UpstreamRequest::new(
                &provider,
                &Method::GET,
                &uri,
                &HeaderMap::new(),
                Bytes::new(),
                &upstream_url(&provider, &uri),
            ),
        )
        .await
        .expect("upstream response");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response
            .oauth_refresh_error()
            .is_some_and(|message| message.contains("缺少 refresh_token")));
        assert_eq!(response.text().await.expect("body"), "expired access token");
    }

    #[tokio::test]
    async fn official_oauth_retries_after_a_large_401_response() {
        use axum::{routing::any, Router};

        let temp = tempfile::tempdir().expect("tempdir");
        let auth_path = temp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": "old-access",
                    "refresh_token": "refresh-token",
                    "last_refresh": chrono::Utc::now().to_rfc3339(),
                }
            })
            .to_string(),
        )
        .expect("auth file");

        let attempts = Arc::new(AtomicUsize::new(0));
        let observed_headers = Arc::new(Mutex::new(Vec::new()));
        let handler_auth_path = auth_path.clone();
        let handler_attempts = attempts.clone();
        let handler_headers = observed_headers.clone();
        let app = Router::new().route(
            "/{*path}",
            any(move |headers: HeaderMap| {
                let auth_path = handler_auth_path.clone();
                let attempts = handler_attempts.clone();
                let observed_headers = handler_headers.clone();
                async move {
                    let authorization = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(ToOwned::to_owned);
                    let account_id = headers
                        .get("ChatGPT-Account-Id")
                        .and_then(|value| value.to_str().ok())
                        .map(ToOwned::to_owned);
                    observed_headers
                        .lock()
                        .expect("observed headers")
                        .push((authorization, account_id));

                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        std::fs::write(
                            auth_path,
                            serde_json::json!({
                                "tokens": {
                                    "access_token": "new-access",
                                    "refresh_token": "refresh-token",
                                    "chatgpt_account_id": "workspace-after-refresh",
                                    "last_refresh": chrono::Utc::now().to_rfc3339(),
                                }
                            })
                            .to_string(),
                        )
                        .expect("rotate auth file");
                        (
                            StatusCode::UNAUTHORIZED,
                            "x".repeat(MAX_UPSTREAM_ERROR_RESPONSE_BYTES + 1),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            r#"{"object":"response","status":"completed","output":[]}"#.to_string(),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut provider = official_provider(&format!("http://{address}/backend-api/codex"));
        provider.auth_ref = Some(format!("file:{}", auth_path.display()));
        provider.account = Some(ProviderAccountInfo {
            account_id: Some("stale-workspace".to_string()),
            ..ProviderAccountInfo::default()
        });
        let store = codex_companion_core::ConfigStore::new(temp.path().join("config.json"));
        let api_service = ApiServiceStore::from_config_store(&store);
        let uri: Uri = "/v1/models".parse().expect("uri");
        let response = send_upstream(
            &reqwest::Client::new(),
            &api_service,
            UpstreamRequest::new(
                &provider,
                &Method::GET,
                &uri,
                &HeaderMap::new(),
                Bytes::new(),
                &upstream_url(&provider, &uri),
            ),
        )
        .await
        .expect("upstream response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.text().await.expect("body"),
            r#"{"object":"response","status":"completed","output":[]}"#
        );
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

        server.abort();
    }

    #[tokio::test]
    async fn non_official_large_streaming_error_response_is_limited() {
        use axum::{body::Body, http::StatusCode, response::Response, routing::any, Router};
        use std::convert::Infallible;

        let oversized_chunk = Bytes::from("x".repeat(MAX_UPSTREAM_ERROR_RESPONSE_BYTES + 1));
        let app = Router::new().route(
            "/{*path}",
            any(move || {
                let oversized_chunk = oversized_chunk.clone();
                async move {
                    let body = Body::from_stream(stream::iter([
                        Ok::<_, Infallible>(Bytes::from_static(b"provider failed: ")),
                        Ok(oversized_chunk),
                    ]));
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(body)
                        .expect("streaming error response")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut provider = official_provider(&format!("http://{address}/v1"));
        provider.kind = ProviderKind::OpenAiCompatible;
        let temp = tempfile::tempdir().expect("tempdir");
        let store = codex_companion_core::ConfigStore::new(temp.path().join("config.json"));
        let api_service = ApiServiceStore::from_config_store(&store);
        let uri: Uri = "/v1/models".parse().expect("uri");
        let response = send_upstream(
            &reqwest::Client::new(),
            &api_service,
            UpstreamRequest::new(
                &provider,
                &Method::GET,
                &uri,
                &HeaderMap::new(),
                Bytes::new(),
                &upstream_url(&provider, &uri),
            ),
        )
        .await
        .expect("upstream response");

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.text().await.expect("limited error body");
        assert!(body.starts_with("provider failed: "));
        assert!(body.ends_with(
            std::str::from_utf8(UPSTREAM_ERROR_RESPONSE_TRUNCATED).expect("marker text")
        ));
        assert!(body.len() <= MAX_UPSTREAM_ERROR_RESPONSE_BYTES);

        server.abort();
    }

    #[tokio::test]
    async fn buffered_success_response_rejects_an_oversized_chunked_body() {
        use axum::{body::Body, response::Response, routing::get, Router};
        use std::convert::Infallible;

        let app = Router::new().route(
            "/",
            get(|| async {
                Response::builder()
                    .body(Body::from_stream(stream::once(async {
                        Ok::<_, Infallible>(Bytes::from("x".repeat(1_025)))
                    })))
                    .expect("response")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let response = reqwest::Client::new()
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect("response");
        let error = read_limited_success_response_body_with_limit(response, 1_024)
            .await
            .expect_err("chunked body should exceed the limit");

        assert!(error.message_text().contains("1 KiB"));
        assert!(error.failure().is_some());
        server.abort();
    }

    fn official_provider(base_url: &str) -> ProviderConfig {
        ProviderConfig {
            id: "official".to_string(),
            name: "Official".to_string(),
            kind: ProviderKind::OfficialCodex,
            base_url: base_url.to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        }
    }

    #[test]
    fn builds_upstream_url_from_v1_base() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "https://api.example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/chat/completions?stream=true".parse().expect("uri");
        assert_eq!(
            upstream_url(&provider, &uri),
            "https://api.example.com/v1/chat/completions?stream=true"
        );
    }

    #[test]
    fn upstream_request_strips_encoding_and_relay_credential_headers() {
        let client = reqwest::Client::new();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("localhost:1455"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer local-relay-key"),
        );
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, br"),
        );
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("42"));
        headers.insert("x-api-key", HeaderValue::from_static("relay-client-secret"));
        headers.insert("api-key", HeaderValue::from_static("untrusted-client-key"));
        headers.insert("x-session-id", HeaderValue::from_static("thread-1"));

        let request = build_upstream_request(
            &client,
            &reqwest::Method::POST,
            "https://api.example.com/v1/responses",
            &headers,
            UpstreamRequestHeaders {
                official_codex: false,
                azure_api_key: false,
                authorization: Some("Bearer upstream-token"),
                chatgpt_account_id: None,
                session_identity: None,
            },
        )
        .build()
        .expect("request");

        let sent = request.headers();
        // 透传 Accept-Encoding 会让上游返回 gzip，relay 不解压时 SSE 预检和
        // 协议转换读到的是压缩字节流(乱码)。
        assert!(!sent.contains_key(header::ACCEPT_ENCODING));
        assert!(!sent.contains_key("x-api-key"));
        assert!(!sent.contains_key("api-key"));
        assert!(!sent.contains_key(header::HOST));
        assert!(!sent.contains_key(header::CONTENT_LENGTH));
        assert_eq!(
            sent.get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer upstream-token")
        );
        assert_eq!(
            sent.get("x-session-id")
                .and_then(|value| value.to_str().ok()),
            Some("thread-1")
        );
    }

    #[test]
    fn azure_request_replaces_client_keys_without_bearer_authorization() {
        let client = reqwest::Client::new();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer relay-client-key"),
        );
        headers.insert("api-key", HeaderValue::from_static("untrusted-client-key"));
        headers.insert("x-api-key", HeaderValue::from_static("relay-client-key"));
        let request = build_upstream_request(
            &client,
            &reqwest::Method::POST,
            "https://fixture.openai.azure.com/openai/v1/responses",
            &headers,
            UpstreamRequestHeaders {
                official_codex: false,
                azure_api_key: true,
                authorization: Some("Bearer azure-resource-key"),
                chatgpt_account_id: None,
                session_identity: None,
            },
        )
        .build()
        .unwrap();
        assert_eq!(request.headers()["api-key"], "azure-resource-key");
        assert_eq!(request.headers().get_all("api-key").iter().count(), 1);
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        assert!(!request.headers().contains_key("x-api-key"));
    }

    #[test]
    fn official_request_forwards_the_real_codex_client_version() {
        let client = reqwest::Client::new();
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("codex_vscode"));
        headers.insert("version", HeaderValue::from_static("0.153.4"));

        let request = build_upstream_request(
            &client,
            &reqwest::Method::POST,
            "https://chatgpt.com/backend-api/codex/responses",
            &headers,
            UpstreamRequestHeaders {
                official_codex: true,
                azure_api_key: false,
                authorization: Some("Bearer upstream-token"),
                chatgpt_account_id: None,
                session_identity: None,
            },
        )
        .build()
        .expect("request");

        assert_eq!(
            request
                .headers()
                .get("originator")
                .and_then(|value| value.to_str().ok()),
            Some("codex_vscode")
        );
        assert_eq!(
            request
                .headers()
                .get("version")
                .and_then(|value| value.to_str().ok()),
            Some("0.153.4")
        );
    }

    #[test]
    fn official_request_uses_client_version_from_request_url_when_header_is_missing() {
        let client = reqwest::Client::new();
        let request = build_upstream_request(
            &client,
            &reqwest::Method::POST,
            "https://chatgpt.com/backend-api/codex/responses?client_version=0.154.0",
            &HeaderMap::new(),
            UpstreamRequestHeaders {
                official_codex: true,
                azure_api_key: false,
                authorization: Some("Bearer upstream-token"),
                chatgpt_account_id: None,
                session_identity: None,
            },
        )
        .build()
        .expect("request");

        assert_eq!(
            request
                .headers()
                .get("version")
                .and_then(|value| value.to_str().ok()),
            Some("0.154.0")
        );
    }

    #[test]
    fn semantic_failure_detection_does_not_reject_valid_incomplete_response() {
        assert!(semantic_failure_message(&json!({
            "status": "failed",
            "error": {"message": "overloaded"}
        }))
        .is_some());
        assert!(semantic_failure_message(&json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message"}]
        }))
        .is_none());
    }

    #[test]
    fn semantic_failure_messages_are_redacted_and_bounded() {
        let detail = format!(
            "AgentAssertion assertion-secret refresh_token=refresh-secret {}",
            "x".repeat(MAX_UPSTREAM_ERROR_MESSAGE_CHARS * 2)
        );
        let message = semantic_failure_message(&json!({
            "type": "error",
            "message": detail
        }))
        .expect("semantic failure");

        assert!(!message.contains("assertion-secret"));
        assert!(!message.contains("refresh-secret"));
        assert!(message.chars().count() <= MAX_UPSTREAM_ERROR_MESSAGE_CHARS);
    }

    #[test]
    fn rewrites_request_model_from_provider_map() {
        let mut model_map = BTreeMap::new();
        model_map.insert("gpt-5-codex".to_string(), "deepseek-chat".to_string());
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "https://api.example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map,
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let body = rewrite_model(
            &provider,
            Bytes::from_static(
                br#"{"model":"gpt-5-codex","input":"hello","reasoning":{"effort":"ultra"}}"#,
            ),
        );
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["model"], "deepseek-chat");
        assert_eq!(value["reasoning"]["effort"], "ultra");
    }

    #[test]
    fn responses_lite_requires_serial_tools_without_changing_history() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            CODEX_RESPONSES_LITE_HEADER,
            HeaderValue::from_static("true"),
        );
        for tools in [json!([]), json!([{"type":"function","name":"lookup"}])] {
            for parallel in [Some(true), Some(false), None] {
                let mut original = json!({
                    "model":"gpt-6.1-sol", "tools":tools,
                    "input":[{"type":"reasoning","id":"rs_test","encrypted_content":"opaque-fixture"},
                        {"type":"function_call_output","call_id":"call_test","output":"retained result"}]
                });
                if let Some(parallel) = parallel {
                    original["parallel_tool_calls"] = json!(parallel);
                }
                let body = normalize_official_responses_input(
                    &provider,
                    &Method::POST,
                    &uri,
                    Bytes::from(original.to_string()),
                    None,
                );
                let body = normalize_responses_lite_input(&Method::POST, &uri, &headers, body);
                let normalized: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(normalized["parallel_tool_calls"], false);
                assert_eq!(normalized["input"], original["input"]);
                assert_eq!(normalized["tools"], original["tools"]);
            }
        }
    }

    #[test]
    fn responses_lite_metadata_and_non_lite_requests_keep_their_contracts() {
        let uri: Uri = "/v1/responses".parse().unwrap();
        for flag in [json!(true), json!(" TRUE ")] {
            let original = json!({"parallel_tool_calls":true,"client_metadata":{
                "ws_request_header_x_openai_internal_codex_responses_lite":flag
            }});
            let body = normalize_responses_lite_input(
                &Method::POST,
                &uri,
                &HeaderMap::new(),
                Bytes::from(original.to_string()),
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["parallel_tool_calls"],
                false
            );
        }
        for uri in [
            "/v1/responses",
            "/v1/responses/compact",
            "/v1/chat/completions",
        ] {
            let original = Bytes::from_static(br#"{"parallel_tool_calls":true,"input":"hello"}"#);
            assert_eq!(
                normalize_responses_lite_input(
                    &Method::POST,
                    &uri.parse().unwrap(),
                    &HeaderMap::new(),
                    original.clone()
                ),
                original
            );
        }
    }

    #[test]
    fn responses_lite_header_is_official_only() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CODEX_RESPONSES_LITE_HEADER,
            HeaderValue::from_static("true"),
        );
        for official_codex in [true, false] {
            let request = build_upstream_request(
                &reqwest::Client::new(),
                &reqwest::Method::POST,
                "https://api.example.test/v1/responses",
                &headers,
                UpstreamRequestHeaders {
                    official_codex,
                    azure_api_key: false,
                    authorization: None,
                    chatgpt_account_id: None,
                    session_identity: None,
                },
            )
            .build()
            .unwrap();
            assert_eq!(
                request.headers().contains_key(CODEX_RESPONSES_LITE_HEADER),
                official_codex
            );
        }
    }

    #[test]
    fn official_requests_preserve_reasoning_history_and_tool_context() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let original = json!({
            "model":"gpt-test", "reasoning":{"effort":"ultra","summary":"auto"},
            "instructions":"Keep the complete context", "service_tier":"priority",
            "parallel_tool_calls":false, "previous_response_id":"resp_fixture",
            "prompt_cache_key":"session-fixture", "include":["message.output_text.logprobs"],
            "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
            "tool_choice":"auto",
            "input":[
                {"role":"user","content":"Earlier question"},
                {"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"fixture-encrypted"},
                {"type":"function_call","id":"fc_fixture","call_id":"call_fixture","name":"lookup","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_fixture","output":"Full result"},
                {"role":"user","content":"Continue"}
            ]
        });
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &"/v1/responses".parse().unwrap(),
            Bytes::from(serde_json::to_vec(&original).unwrap()),
            Some("other-session"),
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        for key in [
            "model",
            "reasoning",
            "input",
            "instructions",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "previous_response_id",
            "prompt_cache_key",
            "service_tier",
        ] {
            assert_eq!(value[key], original[key], "request field changed: {key}");
        }
        assert_eq!(
            value["include"],
            json!([
                "message.output_text.logprobs",
                "reasoning.encrypted_content"
            ])
        );
    }

    #[test]
    fn parses_sse_boundaries_for_standard_and_mixed_line_endings() {
        for input in [
            b"data: one\n\nnext".as_slice(),
            b"data: one\r\n\r\nnext".as_slice(),
            b"data: one\r\rnext".as_slice(),
            b"data: one\n\r\nnext".as_slice(),
            b"data: one\r\n\nnext".as_slice(),
            b"data: one\r\r\nnext".as_slice(),
        ] {
            let boundary = next_sse_block_boundary(input, false).expect("SSE boundary");
            assert_eq!(&input[..boundary.block_end], b"data: one");
            assert_eq!(&input[boundary.drain_len..], b"next");
        }
    }

    #[test]
    fn defers_a_trailing_cr_until_the_next_chunk_or_eof() {
        for input in [b"data: one\r\n\r".as_slice(), b"data: one\r\r".as_slice()] {
            assert_eq!(next_sse_block_boundary(input, false), None);
            let boundary = next_sse_block_boundary(input, true).expect("EOF boundary");
            assert_eq!(&input[..boundary.block_end], b"data: one");
            assert_eq!(boundary.drain_len, input.len());
        }
    }

    #[test]
    fn enforces_the_configured_fifty_mib_sse_frame_boundary() {
        assert_eq!(MAX_SSE_FRAME_BYTES, 50 * 1024 * 1024);
        assert!(!sse_frame_limit_reached(
            MAX_SSE_FRAME_BYTES - 1,
            MAX_SSE_FRAME_BYTES
        ));
        assert!(sse_frame_limit_reached(
            MAX_SSE_FRAME_BYTES,
            MAX_SSE_FRAME_BYTES
        ));
    }

    #[test]
    fn detects_semantic_failure_in_buffered_sse() {
        let error = preflight_buffered_sse(
            concat!(
                "data: {\"type\":\"response.created\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\"}}\n\n",
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Checking\"}\n\n",
                "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":",
                "\"exceeded retry limit, last status: 429 Too Many Requests\"}}}\n\n"
            )
            .as_bytes(),
            true,
        )
        .expect_err("semantic failure");

        assert!(
            matches!(error, StreamPreflightError::Semantic(message) if message.contains("429 Too Many Requests"))
        );
    }

    fn streaming_upstream_for_test(stream: ResponseByteStream) -> UpstreamResponse {
        let response = axum::http::Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(reqwest::Body::wrap_stream(stream))
            .expect("response");
        let response = reqwest::Response::from(response);
        UpstreamResponse {
            status: response.status(),
            headers: response.headers().clone(),
            response: Some(response),
            buffered_body: None,
            prefetched_body: VecDeque::new(),
            opaque_event_stream: false,
            cached_preflight: None,
            inline_compaction: false,
            oauth_refresh_error: None,
            oauth_refresh_failure: None,
            transform: ResponseTransform::None,
            tool_context: ChatToolContext::default(),
            tool_identity: ToolIdentity::default(),
            chat_messages: Vec::new(),
        }
    }

    #[tokio::test]
    async fn compaction_preflight_releases_progress_before_completion() {
        let progress =
            Bytes::from_static(b"data: {\"type\":\"response.compaction.compacting\"}\n\n");
        let source = stream::iter([Ok(progress.clone())]).chain(stream::pending());
        let mut upstream = streaming_upstream_for_test(Box::pin(source));

        tokio::time::timeout(
            Duration::from_secs(1),
            upstream.preflight_stream_failure(true),
        )
        .await
        .expect("compaction progress must not wait for output")
        .expect("preflight");
        assert_eq!(upstream.prefetched_body, VecDeque::from([progress]));
    }

    #[tokio::test]
    async fn compaction_preflight_bounds_silent_and_metadata_only_streams() {
        for prefix in [
            Vec::new(),
            vec![Ok(Bytes::from_static(
                b"data: {\"type\":\"response.created\"}\n\n",
            ))],
        ] {
            let source = stream::iter(prefix).chain(stream::pending());
            let mut upstream = streaming_upstream_for_test(Box::pin(source));
            tokio::time::timeout(
                Duration::from_secs(1),
                upstream.preflight_stream_failure_with_hold(true, Duration::from_millis(10)),
            )
            .await
            .expect("preflight must not hide a live stream indefinitely")
            .expect("preflight");
        }
    }

    #[test]
    fn compaction_buffered_progress_does_not_hide_a_later_failure() {
        let body = concat!(
            "data: {\"type\":\"response.compaction.compacting\"}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"rate limit\"}}}\n\n"
        );
        assert!(matches!(
            preflight_buffered_sse(body.as_bytes(), true),
            Err(StreamPreflightError::Semantic(_))
        ));
    }

    #[test]
    fn distinguishes_partial_sse_prefixes_from_opaque_streams() {
        for prefix in [
            b"".as_slice(),
            b" \r\n".as_slice(),
            b"d".as_slice(),
            b"data".as_slice(),
            b"event:".as_slice(),
            b": keep-alive".as_slice(),
        ] {
            assert!(could_start_sse_frame(prefix));
        }
        for opaque in [
            b"{".as_slice(),
            b"opaque".as_slice(),
            b"\x1f\x8b\x08".as_slice(),
        ] {
            assert!(!could_start_sse_frame(opaque));
        }
    }

    #[test]
    fn stream_preflight_network_errors_keep_network_classification() {
        let error = StreamPreflightError::Network("连接超时".to_string());

        assert!(error.to_string().contains("网络失败"));
        assert_eq!(
            classify_failure(None, &error.classification_text()).kind,
            HealthFailureKind::NetworkFailed
        );
    }

    #[test]
    fn official_codex_normalizes_standard_string_input_to_item_list() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            Bytes::from_static(
                br#"{"model":"gpt-test","input":"hello","max_output_tokens":16,"temperature":0.2,"top_p":0.9,"truncation":"auto","user":"client-user","context_management":{}}"#,
            ),
            None,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["input"][0]["role"], "user");
        assert_eq!(value["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(value["input"][0]["content"][0]["text"], "hello");
        assert_eq!(value["store"], false);
        assert_eq!(value["stream"], true);
        assert!(value.get("parallel_tool_calls").is_none());
        for key in [
            "max_output_tokens",
            "temperature",
            "top_p",
            "truncation",
            "user",
            "context_management",
        ] {
            assert!(value.get(key).is_none(), "{key} should be removed");
        }
    }

    #[test]
    fn official_codex_preserves_existing_input_item_list() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let original =
            Bytes::from_static(br#"{"model":"gpt-test","input":[{"role":"user","content":[]}]}"#);
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            original.clone(),
            None,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["input"][0]["role"], "user");
        assert_eq!(value["store"], false);
        assert_eq!(value["stream"], true);
    }

    #[test]
    fn official_codex_normalizes_cross_provider_input_item_id_prefixes() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            Bytes::from_static(
                br#"{"model":"gpt-test","input":[
                    {"type":"custom_tool_call","id":"item_custom","call_id":"call_1","name":"exec","input":""},
                    {"type":"reasoning","id":"item_reasoning","summary":[]},
                    {"type":"function_call","id":"item_function","call_id":"call_2","name":"lookup","arguments":"{}"},
                    {"type":"message","id":"item_message","role":"assistant","content":[]},
                    {"type":"custom_tool_call","id":"ctc_already_valid","call_id":"call_3","name":"exec","input":""},
                    {"type":"custom_tool_call_output","id":"ctco_output","call_id":"call_1","output":"ok"}
                ]}"#,
            ),
            None,
        );

        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["input"][0]["id"], "ctc_custom");
        assert_eq!(value["input"][1]["id"], "item_reasoning");
        assert_eq!(value["input"][2]["id"], "fc_function");
        assert_eq!(value["input"][3]["id"], "msg_message");
        assert_eq!(value["input"][4]["id"], "ctc_already_valid");
        assert_eq!(value["input"][5]["id"], "ctco_output");
    }

    #[test]
    fn official_legacy_compact_uses_inline_trigger_only_for_native_backend() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses/compact?client_version=0.174.0"
            .parse()
            .unwrap();
        let body = Bytes::from_static(br#"{"model":"gpt-6.2-sol","input":[{"role":"user","content":"keep"},{"type":"compaction_trigger"}]}"#);
        let (rewritten_uri, url, bytes) = inline_compaction_body(
            &provider,
            &Method::POST,
            &uri,
            "https://chatgpt.com/backend-api/codex/responses/compact?client_version=0.174.0",
            &body,
        )
        .unwrap()
        .unwrap();
        assert_eq!(rewritten_uri.path(), "/v1/responses");
        assert!(url.ends_with("/responses?client_version=0.174.0"));
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["input"][0]["content"], "keep");
        assert_eq!(value["input"].as_array().unwrap().len(), 2);
        assert_eq!(value["stream"], false);
        for endpoint in [
            "https://relay.example/v1/responses/compact",
            "https://chatgpt.com/custom/compact",
        ] {
            assert!(
                inline_compaction_body(&provider, &Method::POST, &uri, endpoint, &body)
                    .unwrap()
                    .is_none()
            );
        }
        let mut response = json!({"status":"completed","output":[{"type":"message"}]});
        assert!(adapt_inline_compaction(&mut response).is_err());
        response["output"] = json!([{"type":"compaction","encrypted_content":"opaque"}]);
        adapt_inline_compaction(&mut response).unwrap();
        assert_eq!(response["object"], "response.compaction");
    }

    #[tokio::test]
    async fn inline_compaction_bridge_requires_a_completed_compaction_record() {
        for body in [
            b"<html>not an SSE response</html>".as_slice(),
            br#"{"object":"response","status":"completed","output":[]}"#,
        ] {
            let source = stream::iter([Ok(Bytes::copy_from_slice(body))]);
            let mut upstream = streaming_upstream_for_test(Box::pin(source));
            upstream.transform = ResponseTransform::OfficialCodexStreamToResponse;
            upstream.inline_compaction = true;
            assert!(matches!(
                upstream.preflight_stream_failure(false).await,
                Err(StreamPreflightError::Protocol(_))
            ));
            assert!(!upstream.opaque_event_stream);
        }
        for (status, output, expected) in [
            (
                "completed",
                json!([{"type":"compaction","encrypted_content":"opaque"}]),
                StatusCode::OK,
            ),
            (
                "completed",
                json!([{"type":"message","content":[]}]),
                StatusCode::BAD_GATEWAY,
            ),
            (
                "incomplete",
                json!([{"type":"compaction","encrypted_content":"opaque"}]),
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            let event = json!({"type":format!("response.{status}"),"response":{
                "id":"resp_compact","object":"response","status":status,"output":output,
                "usage":{"input_tokens":100,"output_tokens":10}
            }});
            let source = stream::iter([Ok(Bytes::from(format!("data: {event}\n\n")))]);
            let mut upstream = streaming_upstream_for_test(Box::pin(source));
            upstream.transform = ResponseTransform::OfficialCodexStreamToResponse;
            upstream.inline_compaction = true;
            let dir = tempfile::tempdir().unwrap();
            let result = stream_response(
                ConfigStore::new(dir.path().join("config.json")),
                "request_compact".into(),
                "official".into(),
                upstream,
            )
            .await;
            assert_eq!(result.status(), expected);
            if expected.is_success() {
                let bytes = axum::body::to_bytes(result.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let value: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(value["object"], "response.compaction");
                assert_eq!(value["output"][0]["encrypted_content"], "opaque");
                assert_eq!(value["usage"]["input_tokens"], 100);
            }
        }
    }

    #[test]
    fn official_codex_compact_request_preserves_standalone_compaction_semantics() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses/compact".parse().expect("uri");
        let original = Bytes::from_static(
            br#"{"model":"gpt-test","input":[{"role":"user","content":"hello"}]}"#,
        );

        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            original.clone(),
            None,
        );

        assert_eq!(body, original);
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert!(value.get("stream").is_none());
        assert!(value.get("store").is_none());
    }

    #[test]
    fn official_codex_compact_normalizes_cross_provider_input_item_ids() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses/compact".parse().expect("uri");
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            Bytes::from_static(
                br#"{"model":"gpt-test","input":[{"type":"custom_tool_call","id":"item_99fb83474df510b04e475dc5","call_id":"call_1","name":"exec","input":""}]}"#,
            ),
            None,
        );

        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["input"][0]["id"], "ctc_99fb83474df510b04e475dc5");
        assert!(value.get("stream").is_none());
        assert!(value.get("store").is_none());
    }

    #[test]
    fn compact_request_is_not_translated_to_chat_completions() {
        let mut provider = official_provider("https://api.example.com/v1/chat/completions");
        provider.kind = ProviderKind::OpenAiCompatible;
        let uri: Uri = "/v1/responses/compact".parse().expect("uri");

        assert_eq!(
            response_transform(&provider, &Method::POST, &uri),
            ResponseTransform::None
        );
    }

    #[test]
    fn official_codex_uses_real_client_session_for_cache_identity() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("session-42"));
        let original = Bytes::from_static(br#"{"model":"gpt-test","input":"hello"}"#);
        let identity =
            official_codex_session_identity(&provider, &Method::POST, &uri, &headers, &original);
        assert_eq!(identity.as_deref(), Some("session-42"));
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            original,
            identity.as_deref(),
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["prompt_cache_key"], "session-42");
        assert_eq!(value["include"][0], "reasoning.encrypted_content");
    }

    #[test]
    fn official_codex_preserves_explicit_cache_key() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            Bytes::from_static(
                br#"{"model":"gpt-test","input":"hello","prompt_cache_key":"explicit"}"#,
            ),
            Some("session-42"),
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["prompt_cache_key"], "explicit");
    }

    #[test]
    fn official_codex_converts_system_input_role_to_developer() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        let body = normalize_official_responses_input(
            &provider,
            &Method::POST,
            &uri,
            Bytes::from_static(
                br#"{"model":"gpt-test","input":[{"role":"system","content":[]},{"role":"user","content":[]}]}"#,
            ),
            None,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["input"][0]["role"], "developer");
        assert_eq!(value["input"][1]["role"], "user");
    }

    #[test]
    fn official_codex_bridges_standard_non_stream_responses_requests() {
        let provider = official_provider("https://chatgpt.com/backend-api/codex");
        let uri: Uri = "/v1/responses".parse().expect("uri");
        assert!(official_codex_needs_non_stream_bridge(
            &provider,
            &Method::POST,
            &uri,
            br#"{"model":"gpt-test","input":"hello"}"#,
        ));
        assert!(!official_codex_needs_non_stream_bridge(
            &provider,
            &Method::POST,
            &uri,
            br#"{"model":"gpt-test","input":"hello","stream":true}"#,
        ));
    }

    #[test]
    fn extracts_terminal_response_from_official_codex_sse() {
        let body = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"OK\"}]}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\ndata: [DONE]\n\n";
        let response = terminal_response_from_sse(body).expect("terminal response");
        assert_eq!(response["id"], "resp_1");
        assert_eq!(response["status"], "completed");
        assert_eq!(response["output"][0]["content"][0]["text"], "OK");
    }

    #[test]
    fn extracts_terminal_response_from_cr_only_sse() {
        let body = b"event: response.created\rdata: {\"type\":\"response.created\"}\r\revent: response.completed\rdata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cr\",\"status\":\"completed\",\"output\":[]}}\r\r";
        let response = terminal_response_from_sse(body).expect("terminal response");

        assert_eq!(response["id"], "resp_cr");
        assert_eq!(response["status"], "completed");
    }

    #[test]
    fn default_to_default_model_map_does_not_rewrite_requested_model() {
        let mut model_map = BTreeMap::new();
        model_map.insert("default".to_string(), "default".to_string());
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "https://api.example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map,
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let body = rewrite_model(
            &provider,
            Bytes::from_static(br#"{"model":"gpt-5.5","input":"hello"}"#),
        );
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["model"], "gpt-5.5");
    }

    #[test]
    fn default_model_map_does_not_override_user_selected_model() {
        let mut model_map = BTreeMap::new();
        model_map.insert("default".to_string(), "gpt-5.5".to_string());
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "https://api.example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map,
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let body = rewrite_model(
            &provider,
            Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#),
        );
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["model"], "gpt-5.4");
    }

    #[test]
    fn relay_provider_v1_base_keeps_responses_requests() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::RelayProvider,
            base_url: "https://api.example.com/v1".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/responses?foo=bar".parse().expect("uri");

        assert_eq!(
            upstream_url(&provider, &uri),
            "https://api.example.com/v1/responses?foo=bar"
        );
        assert_eq!(
            response_transform(&provider, &Method::POST, &uri),
            ResponseTransform::None
        );
    }

    #[test]
    fn explicit_chat_endpoint_uses_chat_completions_transform() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::RelayProvider,
            base_url: "https://api.example.com/v1/chat/completions".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/responses?foo=bar".parse().expect("uri");
        let upstream = upstream_url(&provider, &uri);

        assert_eq!(upstream, "https://api.example.com/v1/chat/completions");
        assert_eq!(
            response_transform(&provider, &Method::POST, &uri),
            ResponseTransform::ChatCompletionsToResponses
        );
        assert_eq!(
            chat_completions_url(&provider, &upstream),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn explicit_responses_endpoint_preserves_query_and_skips_transform() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::RelayProvider,
            base_url: "https://api.example.com/v1/responses?api-version=2026-06-09".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/responses?foo=bar".parse().expect("uri");
        let upstream = upstream_url(&provider, &uri);

        assert_eq!(
            upstream,
            "https://api.example.com/v1/responses?api-version=2026-06-09"
        );
        assert_eq!(
            response_transform(&provider, &Method::POST, &uri),
            ResponseTransform::None
        );
    }

    #[test]
    fn explicit_responses_endpoint_routes_compact_to_the_compact_endpoint() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::RelayProvider,
            base_url: "https://api.example.com/v1/responses?api-version=2026-06-09".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/responses/compact".parse().expect("uri");

        assert_eq!(
            upstream_url(&provider, &uri),
            "https://api.example.com/v1/responses/compact?api-version=2026-06-09"
        );
        assert_eq!(
            response_transform(&provider, &Method::POST, &uri),
            ResponseTransform::None
        );
    }

    #[test]
    fn chat_bridge_namespace_collisions_preserve_every_tool_and_history_identity() {
        let request = json!({"tools":[
            {"type":"namespace","name":"alpha","tools":[{"type":"function","name":"beta__run","parameters":{"type":"object"}}]},
            {"type":"function","name":"alpha__beta__run","parameters":{"type":"object"}},
            {"type":"namespace","name":"alpha__beta","tools":[{"type":"function","name":"run","parameters":{"type":"object"}}]}],
            "input":[{"type":"function_call","namespace":"alpha","name":"beta__run","call_id":"c","arguments":"{}"}],
            "tool_choice":{"type":"function","namespace":"alpha__beta","name":"run"}});
        let (body, context, _) =
            responses_body_to_chat_completions(Bytes::from(request.to_string()), "p", false);
        let body: Value = serde_json::from_slice(&body).unwrap();
        let names = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(names.len(), 3);
        assert!(names.contains("alpha__beta__run"));
        for (namespace, name) in [("alpha", "beta__run"), ("alpha__beta", "run")] {
            let wire = context.chat_name_for_response_function(name, Some(namespace));
            assert_ne!(wire, "alpha__beta__run");
            let restored = response_tool_call_item("c", &wire, "{}", "completed", &context);
            assert_eq!(restored["namespace"], namespace);
            assert_eq!(restored["name"], name);
        }
        let mut reordered = request;
        reordered["tools"].as_array_mut().unwrap().reverse();
        let second = ChatToolContext::from_request(&reordered);
        assert_eq!(
            context.namespace_name_to_chat_name,
            second.namespace_name_to_chat_name
        );
        assert_eq!(
            body["messages"][0]["tool_calls"][0]["function"]["name"],
            context.chat_name_for_response_function("beta__run", Some("alpha"))
        );
        assert_eq!(
            body["tool_choice"]["function"]["name"],
            context.chat_name_for_response_function("run", Some("alpha__beta"))
        );
    }

    #[test]
    fn chat_bridge_relabels_saved_namespace_calls_when_the_catalog_grows() {
        let namespace = json!({"type":"namespace","name":"files","tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]});
        let previous = ChatToolContext::from_request(&json!({"tools":[namespace.clone()]}));
        store_chat_history(
            "namespace-history-collision",
            "resp_saved_collision",
            ChatHistoryEntry {
                messages: vec![
                    json!({"role":"assistant","tool_calls":[{"id":"call_read","type":"function","function":{"name":"files__read","arguments":"{}"}}]}),
                ],
                tool_context: previous,
            },
            None,
        );
        let top = json!({"type":"function","name":"files__read","parameters":{"type":"object"}});
        let (body, context, _) = responses_body_to_chat_completions(
            Bytes::from(json!({"previous_response_id":"resp_saved_collision","tools":[top.clone()],"input":[{"type":"function_call_output","call_id":"call_read","output":"ok"}]}).to_string()),
            "namespace-history-collision",
            false,
        );
        let request: Value = serde_json::from_slice(&body).unwrap();
        let alias = context.chat_name_for_response_function("read", Some("files"));
        assert_ne!(alias, "files__read");
        assert_eq!(
            request["messages"][0]["tool_calls"][0]["function"]["name"],
            alias
        );
        assert_eq!(
            request["messages"][0]["tool_calls"][0]["function"]["arguments"],
            "{}"
        );
        assert_eq!(request["messages"][1]["tool_call_id"], "call_read");
        assert_eq!(request["tools"].as_array().unwrap().len(), 2);

        let previous_top = ChatToolContext::from_request(&json!({"tools":[top]}));
        let reverse = ChatToolContext::from_request_with_previous(
            &json!({"tools":[namespace]}),
            Some(&previous_top),
        );
        assert_eq!(
            reverse.lookup("files__read").unwrap().kind,
            ChatToolKind::Function
        );
        assert_ne!(
            reverse.chat_name_for_response_function("read", Some("files")),
            "files__read"
        );
    }

    #[test]
    fn chat_bridge_drops_compaction_empty_user_but_keeps_history_and_schema_data() {
        let request = json!({"input":[{"role":"user","content":"task"},{"role":"user","content":[{"type":"input_text","text":""}]},
            {"role":"developer","content":"<command_sessions>running</command_sessions>"}],
            "tools":[{"type":"function","name":"read","parameters":{"type":"object","encrypted":true,"properties":{"encrypted":{"type":"boolean"},"x":{"type":"string","encrypted":true,"default":{"encrypted":true},"examples":[{"encrypted":true}]}}}}]});
        let (body, _, _) =
            responses_body_to_chat_completions(Bytes::from(request.to_string()), "p", false);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["content"], "task");
        assert_eq!(
            body["messages"][1]["content"],
            "<command_sessions>running</command_sessions>"
        );
        let schema = &body["tools"][0]["function"]["parameters"];
        assert!(schema.get("encrypted").is_none());
        assert!(schema["properties"]["x"].get("encrypted").is_none());
        assert_eq!(schema["properties"]["encrypted"]["type"], "boolean");
        assert_eq!(schema["properties"]["x"]["default"]["encrypted"], true);
        assert_eq!(schema["properties"]["x"]["examples"][0]["encrypted"], true);
    }

    #[test]
    fn reasoning_only_chat_turns_report_failure_or_incomplete_with_usage() {
        assert!(matches!(
            preflight_sse_block(r#"data: {"choices":[{"delta":{},"finish_reason":""}]}"#),
            StreamPreflight::Continue
        ));
        for (finish, status, event) in [
            ("length", "incomplete", "response.incomplete"),
            ("stop", "failed", "response.failed"),
        ] {
            let response = chat_json_to_responses_json(
                json!({"id":"chatcmpl_r","choices":[{"message":{"content":null,"reasoning_content":"thinking"},"finish_reason":finish}],"usage":{"completion_tokens":9}}),
                &ChatToolContext::default(),
            );
            assert_eq!(response["status"], status);
            assert_eq!(response["usage"]["output_tokens"], 9);
            let mut state = ChatSseTransformState::default();
            state.push_chunk(format!("data: {}\n\n",json!({"id":"chatcmpl_r","choices":[{"delta":{"reasoning_content":"thinking"},"finish_reason":finish}],"usage":{"completion_tokens":9}})).as_bytes());
            state.finish_stream();
            let events = state
                .pending
                .iter()
                .map(|b| serde_json::from_slice::<Value>(&b[6..b.len() - 2]).unwrap())
                .collect::<Vec<_>>();
            let terminal = events.last().unwrap();
            assert_eq!(terminal["type"], event);
            assert_eq!(terminal["response"]["usage"]["output_tokens"], 9);
            assert!(!events.iter().any(|v| v["type"] == "response.completed"));
        }
        let mut state = ChatSseTransformState::default();
        state.push_chunk(b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":\"\"}]}\n\n");
        assert!(!state.saw_terminal_signal);
        state.finish_stream();
        assert!(state
            .pending
            .iter()
            .any(|b| String::from_utf8_lossy(b).contains("response.failed")));
    }

    #[test]
    fn converted_message_ids_are_stable_unique_and_use_message_prefix() {
        let first = chat_json_to_responses_json(
            json!({"id":"chatcmpl_a","choices":[{"message":{"content":"a"}}]}),
            &ChatToolContext::default(),
        );
        let second = chat_json_to_responses_json(
            json!({"id":"resp_b","choices":[{"message":{"content":"b"}}]}),
            &ChatToolContext::default(),
        );
        assert_eq!(first["output"][0]["id"], "msg_chatcmpl_a_0");
        assert_eq!(second["output"][0]["id"], "msg_b_0");
        let mut state = ChatSseTransformState::default();
        state.response_id = "resp_b".into();
        assert_eq!(state.message_item(true)["id"], second["output"][0]["id"]);
    }

    #[test]
    fn omitted_stream_defaults_to_non_streaming_in_chat_bridge() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(br#"{"model":"gpt-test","input":"hello"}"#),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["stream"], false);
        assert!(value.get("stream_options").is_none());
    }

    #[test]
    fn converts_responses_body_to_chat_messages() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{"model":"gpt-5-codex","instructions":"be brief","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}],"stream":true}"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");

        assert_eq!(value["model"], "gpt-5-codex");
        assert_eq!(value["messages"][0]["role"], "system");
        assert_eq!(value["messages"][0]["content"], "be brief");
        assert_eq!(value["messages"][1]["role"], "user");
        assert_eq!(value["messages"][1]["content"], "hello");
        assert!(value.get("messages").and_then(Value::as_array).is_some());
    }

    #[test]
    fn preserves_ultra_effort_for_chat_completions() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{"model":"gpt-5.6-sol","input":"hello","reasoning":{"effort":"ultra"}}"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");

        assert_eq!(value["reasoning_effort"], "ultra");
        assert!(value.get("reasoning").is_none());
    }

    #[test]
    fn normalizes_chat_function_parameter_root_schema() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{"tools":[{"type":"function","function":{"name":"lookup","parameters":{"properties":{"q":{"type":"string"}}}}}]}"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            value.pointer("/tools/0/function/parameters/type"),
            Some(&Value::String("object".to_string()))
        );
    }

    #[test]
    fn injects_prompt_cache_key_only_for_supported_chat_upstreams() {
        let request =
            Bytes::from_static(br#"{"metadata":{"session_id":"session-123"},"input":"hello"}"#);
        let (enabled, _, _) = responses_body_to_chat_completions(request.clone(), "p", true);
        let (disabled, _, _) = responses_body_to_chat_completions(request, "p", false);
        let enabled: Value = serde_json::from_slice(&enabled).expect("enabled json");
        let disabled: Value = serde_json::from_slice(&disabled).expect("disabled json");
        assert_eq!(enabled["prompt_cache_key"], "session-123");
        assert!(disabled.get("prompt_cache_key").is_none());
    }

    #[test]
    fn converts_codex_tool_types_to_chat_functions_and_messages() {
        let (body, context, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                "model":"gpt-5.4",
                "tools":[
                    {"type":"custom","name":"apply_patch","description":"Apply a patch"},
                    {"type":"tool_search"},
                    {"type":"namespace","name":"github","tools":[
                        {"type":"function","name":"search_issues","parameters":{"type":"object"}}
                    ]}
                ],
                "tool_choice":{"type":"function","name":"search_issues","namespace":"github"},
                "input":[
                    {"type":"function_call","call_id":"call_ns","name":"search_issues","namespace":"github","arguments":"{\"q\":\"bug\"}"},
                    {"type":"function_call_output","call_id":"call_ns","output":{"items":[]}},
                    {"type":"custom_tool_call","call_id":"call_custom","name":"apply_patch","input":"*** Begin Patch"},
                    {"type":"custom_tool_call_output","call_id":"call_custom","output":"ok"},
                    {"type":"tool_search_call","call_id":"call_search","arguments":{"query":"gmail"}},
                    {"type":"tool_search_output","call_id":"call_search","output":[]}
                ]
            }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let tool_names = value["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(
            tool_names,
            vec!["apply_patch", "tool_search", "github__search_issues"]
        );
        assert_eq!(
            value.pointer("/tool_choice/function/name"),
            Some(&Value::String("github__search_issues".to_string()))
        );
        assert_eq!(
            value.pointer("/messages/0/tool_calls/0/function/name"),
            Some(&Value::String("github__search_issues".to_string()))
        );
        assert_eq!(value["messages"][1]["role"], "tool");
        assert_eq!(
            value.pointer("/messages/2/tool_calls/0/function/name"),
            Some(&Value::String("apply_patch".to_string()))
        );
        assert_eq!(
            context
                .lookup("github__search_issues")
                .map(|spec| &spec.kind),
            Some(&ChatToolKind::Namespace)
        );
    }

    #[test]
    fn attaches_responses_reasoning_to_the_following_assistant_message() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"thinking-model",
                    "input":[
                        {"type":"reasoning","summary":[{"type":"summary_text","text":"first thought"}]},
                        {"type":"message","role":"assistant","content":"First answer."},
                        {"type":"reasoning","summary":[{"type":"summary_text","text":"second thought"}]},
                        {"type":"message","role":"assistant","content":"Second answer."},
                        {"type":"message","role":"user","content":"Continue"}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[0]["reasoning_content"], "first thought");
        assert_eq!(messages[1]["reasoning_content"], "second thought");
        assert!(messages[2].get("reasoning_content").is_none());
    }

    #[test]
    fn preserves_object_and_detail_array_reasoning_fields() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "input":[
                        {"type":"message","role":"assistant","content":"First","reasoning":{"summary":"object thought"}},
                        {"type":"message","role":"assistant","content":"Second","reasoning_details":[{"type":"reasoning.text","text":"detail thought"}]}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[0]["reasoning_content"], "object thought");
        assert_eq!(messages[1]["reasoning_content"], "detail thought");
    }

    #[test]
    fn keeps_reasoning_with_tool_calls_and_the_final_answer() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"thinking-model",
                    "input":[
                        {"type":"reasoning","summary":[{"type":"summary_text","text":"need a tool"}]},
                        {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},
                        {"type":"function_call_output","call_id":"call_1","output":"result"},
                        {"type":"reasoning","summary":[{"type":"summary_text","text":"now answer"}]},
                        {"type":"message","role":"assistant","content":"Done."}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[0]["reasoning_content"], "need a tool");
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["reasoning_content"], "now answer");
    }

    #[test]
    fn appends_trailing_reasoning_before_a_user_turn_boundary() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "input":[
                        {"type":"message","role":"assistant","content":"Done.","reasoning_content":"embedded"},
                        {"type":"reasoning","summary":[{"type":"summary_text","text":"trailing"}]},
                        {"type":"message","role":"user","content":"Continue"}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[0]["reasoning_content"], "embedded\n\ntrailing");
        assert!(messages[1].get("reasoning_content").is_none());
    }

    #[test]
    fn forwards_tool_result_images_as_native_chat_media() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"gpt-5.6-sol",
                    "input":[
                        {"type":"function_call","call_id":"call_image","name":"view_image","arguments":"{}"},
                        {"type":"function_call_output","call_id":"call_image","output":[
                            {"type":"image","mimeType":"image/png","data":"aGVsbG8="},
                            {"type":"text","text":"preview ready"}
                        ]}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[1]["role"], "tool");
        assert!(!messages[1]["content"]
            .as_str()
            .expect("tool content")
            .contains("aGVsbG8="));
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2].pointer("/content/1/image_url/url"),
            Some(&Value::String("data:image/png;base64,aGVsbG8=".to_string()))
        );
    }

    #[test]
    fn forwards_json_encoded_and_remote_tool_result_images() {
        let output = json!({
            "content": [{
                "type": "input_image",
                "image_url": {
                    "url": "https://example.com/preview.png",
                    "detail": "high"
                }
            }]
        })
        .to_string();
        let (content, media) = tool_output_content_and_media(&Value::String(output));

        assert!(!content.contains("https://example.com/preview.png"));
        assert_eq!(media.len(), 1);
        assert_eq!(
            media[0].pointer("/image_url/url"),
            Some(&Value::String(
                "https://example.com/preview.png".to_string()
            ))
        );
        assert_eq!(
            media[0].pointer("/image_url/detail"),
            Some(&Value::String("high".to_string()))
        );
    }

    #[test]
    fn forwards_large_whole_string_tool_image_data_url() {
        let data_url = format!("data:image/png;base64,{}", "aGVsbG8=".repeat(1_100));
        let (content, media) = tool_output_content_and_media(&Value::String(data_url.clone()));

        assert_eq!(content, TOOL_RESULT_IMAGE_MARKER);
        assert_eq!(
            media[0].pointer("/image_url/url").and_then(Value::as_str),
            Some(data_url.as_str())
        );
    }

    #[test]
    fn media_tool_outputs_clamp_residual_base64_but_text_only_outputs_are_stable() {
        let text_only = r#"{ "content": [{"type":"text","text":"ordinary result"}] }"#;
        let (content, media) = tool_output_content_and_media(&Value::String(text_only.to_string()));
        assert_eq!(content, text_only);
        assert!(media.is_empty());

        let bare_base64 = "A".repeat(BASE64ISH_MIN_BYTES);
        let (content, media) = tool_output_content_and_media(&Value::String(bare_base64.clone()));
        assert_eq!(content, bare_base64);
        assert!(media.is_empty());

        let (content, media) = tool_output_content_and_media(&json!({
            "content": [
                {"type":"image","mimeType":"image/png","data":"aGVsbG8="},
                {"type":"text","text":"caption"}
            ],
            "raw": "A".repeat(BASE64ISH_MIN_BYTES)
        }));
        assert_eq!(media.len(), 1);
        assert!(content.contains("omitted"));
        assert!(!content.contains(&"A".repeat(BASE64ISH_MIN_BYTES)));
    }

    #[test]
    fn flushes_parallel_tool_media_after_the_complete_tool_batch() {
        let (body, _, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "input":[
                        {"type":"function_call","call_id":"call_1","name":"first","arguments":"{}"},
                        {"type":"function_call","call_id":"call_2","name":"second","arguments":"{}"},
                        {"type":"function_call_output","call_id":"call_1","output":{"type":"image","mimeType":"image/png","data":"aGVsbG8="}},
                        {"type":"function_call_output","call_id":"call_2","output":"done"},
                        {"type":"message","role":"user","content":"continue"}
                    ]
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let messages = value["messages"].as_array().expect("messages");

        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["tool_calls"].as_array().map(Vec::len), Some(2));
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"][1]["type"], "image_url");
        assert_eq!(messages[4]["role"], "user");
        assert_eq!(messages[4]["content"], "continue");
    }

    #[test]
    fn forwards_anthropic_shaped_tool_images() {
        let (content, media) = tool_output_content_and_media(&json!({
            "content": [{
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": "YWJj"
                }
            }]
        }));

        assert!(!content.contains("YWJj"));
        assert_eq!(
            media[0].pointer("/image_url/url"),
            Some(&Value::String("data:image/jpeg;base64,YWJj".to_string()))
        );
    }

    #[test]
    fn collects_additional_tools_from_top_level_input_and_overrides() {
        let (body, context, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"gpt-5.4",
                    "additional_tools":[
                        {"type":"custom","name":"top_level_tool"}
                    ],
                    "input":{
                        "type":"message",
                        "role":"user",
                        "content":"use tools",
                        "additional_tools":[
                            {"type":"namespace","name":"github","tools":[
                                {"type":"function","name":"search_issues","parameters":{"type":"object"}}
                            ]}
                        ]
                    },
                    "override":{
                        "additional_tools":[
                            {"type":"function","name":"override_tool","parameters":{"type":"object"}}
                        ]
                    },
                    "overrides":[{
                        "additional_tools":[{"type":"tool_search"}]
                    }],
                    "tool_choice":{"type":"function","name":"search_issues","namespace":"github"}
                }"#,
            ),
            "p",
            false,
        );
        let value: Value = serde_json::from_slice(&body).expect("json");
        let tool_names = value["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(
            tool_names,
            vec![
                "top_level_tool",
                "github__search_issues",
                "override_tool",
                "tool_search"
            ]
        );
        assert_eq!(
            value.pointer("/tool_choice/function/name"),
            Some(&Value::String("github__search_issues".to_string()))
        );
        assert_eq!(
            value.pointer("/messages/0/content"),
            Some(&json!("use tools"))
        );
        assert_eq!(
            context
                .lookup("github__search_issues")
                .map(|spec| &spec.kind),
            Some(&ChatToolKind::Namespace)
        );
    }

    #[test]
    fn restores_custom_tool_search_and_namespace_calls_from_chat_response() {
        let request = json!({
            "tools": [
                {"type":"custom","name":"apply_patch"},
                {"type":"tool_search"},
                {"type":"namespace","name":"github","tools":[
                    {"type":"function","name":"search_issues","parameters":{"type":"object"}}
                ]}
            ]
        });
        let context = ChatToolContext::from_request(&request);
        let response = chat_json_to_responses_json(
            json!({
                "id": "chatcmpl_tools",
                "model": "gpt-5.4",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [
                            {
                                "id": "call_custom",
                                "type": "function",
                                "function": {"name":"apply_patch","arguments":"{\"input\":\"patch text\"}"}
                            },
                            {
                                "id": "call_search",
                                "type": "function",
                                "function": {"name":"tool_search","arguments":"{\"query\":\"gmail\",\"limit\":5}"}
                            },
                            {
                                "id": "call_ns",
                                "type": "function",
                                "function": {"name":"github__search_issues","arguments":"{\"q\":\"bug\"}"}
                            }
                        ]
                    }
                }]
            }),
            &context,
        );

        assert_eq!(response["output"][0]["type"], "custom_tool_call");
        assert_eq!(response["output"][0]["input"], "patch text");
        assert_eq!(response["output"][1]["type"], "tool_search_call");
        assert_eq!(response["output"][1]["arguments"]["query"], "gmail");
        assert_eq!(response["output"][2]["type"], "function_call");
        assert_eq!(response["output"][2]["name"], "search_issues");
        assert_eq!(response["output"][2]["namespace"], "github");
    }

    #[test]
    fn preserves_chat_url_citations_and_cached_usage_in_responses() {
        let response = chat_json_to_responses_json(
            json!({
                "id": "chatcmpl_citation",
                "model": "gpt-6.1-sol",
                "choices": [{"message": {
                    "role": "assistant",
                    "content": "See source",
                    "annotations": [{"type":"url_citation","url":"https://example.com","title":"Source","start_index":4,"end_index":10}]
                }}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
                    "prompt_tokens_details": {"cached_tokens": 80}, "cache_creation_input_tokens": 5}
            }),
            &ChatToolContext::default(),
        );
        assert_eq!(
            response["output"][0]["content"][0]["annotations"][0]["url"],
            "https://example.com"
        );
        assert_eq!(
            response["usage"]["input_tokens_details"]["cached_tokens"],
            80
        );
        assert_eq!(response["usage"]["cache_creation_input_tokens"], 5);
    }

    #[test]
    fn restores_previous_response_history_for_tool_result_follow_up() {
        let provider_id = "history-provider";
        let (first_body, first_context, first_messages) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"gpt-5.4",
                    "tools":[{"type":"custom","name":"apply_patch"}],
                    "input":"fix it"
                }"#,
            ),
            provider_id,
            false,
        );
        let first_request: Value = serde_json::from_slice(&first_body).expect("json");
        assert_eq!(first_request["messages"][0]["content"], "fix it");

        let chat_response = json!({
            "id": "chatcmpl_history",
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"patch\"}"
                        }
                    }]
                }
            }]
        });
        let converted = chat_json_to_responses_json(chat_response.clone(), &first_context);
        store_non_stream_chat_history(
            provider_id,
            &converted,
            &chat_response,
            &first_context,
            &first_messages,
            None,
        );

        let (follow_up_body, follow_up_context, _) = responses_body_to_chat_completions(
            Bytes::from_static(
                br#"{
                    "model":"gpt-5.4",
                    "previous_response_id":"resp_chatcmpl_history",
                    "input":[{
                        "type":"custom_tool_call_output",
                        "call_id":"call_patch",
                        "output":"ok"
                    }]
                }"#,
            ),
            provider_id,
            false,
        );
        let follow_up: Value = serde_json::from_slice(&follow_up_body).expect("json");

        assert_eq!(follow_up["messages"][0]["content"], "fix it");
        assert_eq!(
            follow_up.pointer("/messages/1/tool_calls/0/function/name"),
            Some(&Value::String("apply_patch".to_string()))
        );
        assert_eq!(follow_up["messages"][2]["role"], "tool");
        assert_eq!(
            follow_up_context
                .lookup("apply_patch")
                .map(|spec| &spec.kind),
            Some(&ChatToolKind::Custom)
        );
    }

    #[test]
    fn restores_previous_response_history_from_sqlite_after_memory_cache_is_cleared() {
        let temp = tempfile::tempdir().expect("temp");
        let config_store = ConfigStore::new(temp.path().join("config.json"));
        let api_service = ApiServiceStore::from_config_store(&config_store);
        api_service.initialize().expect("initialize api service");
        let provider_id = "persistent-history-provider";
        let (first_body, first_context, first_messages) =
            responses_body_to_chat_completions_with_store(
                Bytes::from_static(
                    br#"{
                        "model":"gpt-5.4",
                        "tools":[{"type":"custom","name":"apply_patch"}],
                        "input":"persist this context"
                    }"#,
                ),
                provider_id,
                false,
                Some(&api_service),
            );
        let first_request: Value = serde_json::from_slice(&first_body).expect("first request");
        assert_eq!(
            first_request["messages"][0]["content"],
            "persist this context"
        );

        let chat_response = json!({
            "id": "chatcmpl_persisted",
            "model": "gpt-5.4",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_persisted",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": "{\"input\":\"patch\"}"
                        }
                    }]
                }
            }]
        });
        let converted = chat_json_to_responses_json(chat_response.clone(), &first_context);
        store_non_stream_chat_history(
            provider_id,
            &converted,
            &chat_response,
            &first_context,
            &first_messages,
            Some(&api_service),
        );

        let cache = CHAT_HISTORY.get_or_init(|| Mutex::new(ChatHistoryStore::default()));
        cache
            .lock()
            .expect("chat history cache")
            .entries
            .remove(&chat_history_key(provider_id, "resp_chatcmpl_persisted"));

        let (follow_up_body, follow_up_context, _) = responses_body_to_chat_completions_with_store(
            Bytes::from_static(
                br#"{
                        "model":"gpt-5.4",
                        "previous_response_id":"resp_chatcmpl_persisted",
                        "input":[{
                            "type":"custom_tool_call_output",
                            "call_id":"call_persisted",
                            "output":"ok"
                        }]
                    }"#,
            ),
            provider_id,
            false,
            Some(&api_service),
        );
        let follow_up: Value = serde_json::from_slice(&follow_up_body).expect("follow-up");

        assert_eq!(follow_up["messages"][0]["content"], "persist this context");
        assert_eq!(
            follow_up.pointer("/messages/1/tool_calls/0/function/name"),
            Some(&Value::String("apply_patch".to_string()))
        );
        assert_eq!(follow_up["messages"][2]["role"], "tool");
        assert_eq!(
            follow_up_context
                .lookup("apply_patch")
                .map(|spec| &spec.kind),
            Some(&ChatToolKind::Custom)
        );
    }

    #[test]
    fn chat_sse_transform_emits_response_completed() {
        let mut state = ChatSseTransformState::default();
        state.push_chunk(
            br#"data: {"id":"chatcmpl_1","model":"deepseek-chat","choices":[{"delta":{"content":"ok"},"finish_reason":null}]}

"#,
        );
        state.push_chunk(
            br#"data: {"id":"chatcmpl_tools","model":"gpt-5.4","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}

"#,
        );
        state.push_chunk(
            br#"data: [DONE]

"#,
        );
        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();

        assert!(output.contains("response.output_text.delta"));
        assert!(output.contains("response.completed"));
        assert!(output.contains("ok"));
    }

    #[test]
    fn chat_sse_transform_accepts_cr_only_boundaries() {
        let mut state = ChatSseTransformState::default();
        state.push_chunk(
            b"data: {\"id\":\"chatcmpl_cr\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\r\rdata: [DONE]\r\r",
        );
        state.finish_stream();

        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        assert!(output.contains("response.output_text.delta"));
        assert!(output.contains("response.completed"));
        assert!(!output.contains("response.failed"));
    }

    #[test]
    fn chat_sse_transform_preserves_utf8_across_transport_chunks() {
        let mut state = ChatSseTransformState::default();
        let event = concat!(
            "data: {\"id\":\"chatcmpl_utf8\",\"model\":\"deepseek-chat\",",
            "\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":\"stop\"}]}\n\n"
        )
        .as_bytes();
        let split = event
            .windows("你".len())
            .position(|window| window == "你".as_bytes())
            .expect("utf8 character")
            + 1;

        state.push_chunk(&event[..split]);
        state.push_chunk(&event[split..]);
        state.finish_stream();

        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        assert!(output.contains("你好"));
        assert!(!output.contains('\u{fffd}'));
        assert!(output.contains("response.completed"));
    }

    #[test]
    fn chat_sse_transform_reports_incomplete_eof_as_failed() {
        let mut state = ChatSseTransformState::default();
        state.push_chunk(
            br#"data: {"id":"chatcmpl_cut","model":"deepseek-chat","choices":[{"delta":{"content":"partial"},"finish_reason":null}]}

"#,
        );

        state.finish_stream();

        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        assert!(output.contains("response.failed"));
        assert!(output.contains("upstream_stream_incomplete"));
        assert!(!output.contains("response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_transform_stops_reading_after_a_frame_overflow() {
        let polls = Arc::new(AtomicUsize::new(0));
        let upstream_polls = polls.clone();
        let upstream = stream::unfold(0_u8, move |step| {
            let upstream_polls = upstream_polls.clone();
            async move {
                upstream_polls.fetch_add(1, Ordering::SeqCst);
                match step {
                    0 => Some((Ok::<Bytes, io::Error>(Bytes::from(vec![b'x'; 64])), 1)),
                    1 => Some((Ok(Bytes::from_static(b"data: [DONE]\n\n")), 2)),
                    _ => None,
                }
            }
        });
        let state = ChatSseTransformState::default().with_frame_limit(64);

        let output = chat_sse_to_responses_stream(upstream, state)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(&chunk.expect("chunk")).into_owned())
            .collect::<String>();

        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert!(output.contains("response.failed"));
        assert!(output.contains("upstream_stream_incomplete"));
        assert!(output.len() < 4 * 1024);
    }

    #[tokio::test]
    async fn chat_sse_transform_stops_after_completion_and_drains_pending_events() {
        let polls = Arc::new(AtomicUsize::new(0));
        let upstream_polls = polls.clone();
        let upstream = stream::unfold(0_u8, move |step| {
            let upstream_polls = upstream_polls.clone();
            async move {
                upstream_polls.fetch_add(1, Ordering::SeqCst);
                match step {
                    0 => Some((
                        Ok::<Bytes, io::Error>(Bytes::from_static(
                            br#"data: {"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}

data: [DONE]

"#,
                        )),
                        1,
                    )),
                    1 => Some((
                        Ok(Bytes::from_static(
                            br#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"ignored","arguments":"{}"}}]}}]}

"#,
                        )),
                        2,
                    )),
                    _ => None,
                }
            }
        });

        let output = chat_sse_to_responses_stream(upstream, ChatSseTransformState::default())
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(&chunk.expect("chunk")).into_owned())
            .collect::<String>();

        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert!(output.contains("response.completed"));
        assert!(output.contains("done"));
        assert!(!output.contains("ignored"));
    }

    #[test]
    fn chat_sse_transform_bounds_retained_text_and_tool_arguments() {
        let mut state = ChatSseTransformState::default().with_retained_output_limit(16);
        state.push_chunk(
            format!(
                "data: {}\n\n",
                json!({
                    "choices": [{"delta": {"content": "hello"}}]
                })
            )
            .as_bytes(),
        );
        state.push_chunk(
            format!(
                "data: {}\n\n",
                json!({
                    "choices": [{"delta": {"tool_calls": [{
                        "index": 0,
                        "id": "call",
                        "function": {"name": "tool", "arguments": "12345678"}
                    }]}}]
                })
            )
            .as_bytes(),
        );

        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        assert!(state.stop_upstream);
        assert_eq!(state.retained_output_bytes, 0);
        assert!(state.text.is_empty());
        assert!(state.tools.is_empty());
        assert!(output.contains("response.failed"));
        assert!(output.contains("Chat Completions 输出达到 16 字节"));
        assert!(!output.contains("response.completed"));
    }

    #[tokio::test]
    async fn chat_sse_transform_bounds_pending_output_events() {
        let frame = format!(
            "data: {}\n\n",
            json!({
                "choices": [{"delta": {"content": "x".repeat(64)}}]
            })
        );
        let upstream = stream::iter([Ok::<Bytes, io::Error>(Bytes::from(frame.repeat(64)))]);
        let state = ChatSseTransformState::default().with_pending_limit(4 * 1024);

        let output = chat_sse_to_responses_stream(upstream, state)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| String::from_utf8_lossy(&chunk.expect("chunk")).into_owned())
            .collect::<String>();

        assert!(output.contains("response.failed"));
        assert!(output.contains("事件输出达到 4 KiB"));
        assert!(!output.contains("response.completed"));
        assert!(output.len() < 4 * 1024);
    }

    #[test]
    fn direct_responses_sse_observer_reports_incomplete_eof() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.keep().join("config.json"));
        store.load().expect("initialize config");
        let mut state = ResponsesSseObserverState::new(
            store.clone(),
            "official".to_string(),
            "request-1".to_string(),
        );
        state.push_chunk(
            br#"data: {"type":"response.created","response":{"id":"resp_1","model":"gpt-test"}}

"#,
        );

        state.finish_stream();

        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        assert!(output.contains("response.failed"));
        assert!(output.contains("upstream_stream_incomplete"));
        assert_eq!(
            store
                .load()
                .expect("config")
                .health
                .get("official")
                .and_then(|health| health.last_failure_kind.clone()),
            Some(codex_companion_core::HealthFailureKind::UpstreamFailed)
        );
    }

    #[tokio::test]
    async fn compaction_stream_keepalive_preserves_output_and_waits_for_terminal_event() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.path().join("config.json"));
        store.load().expect("initialize config");
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let source = stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (chunk, receiver))
        });
        let state = ResponsesSseObserverState::new(store, "p".into(), "request-keepalive".into());
        let mut output = responses_sse_observer_stream_with_keepalive(
            Box::pin(source),
            state,
            Duration::from_millis(10),
        );
        // There may be no upstream body bytes yet after HTTP 200.
        assert_eq!(output.next().await.unwrap().unwrap(), STREAM_KEEPALIVE);
        assert_eq!(output.next().await.unwrap().unwrap(), STREAM_KEEPALIVE);

        let partial = Bytes::from_static(b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"");
        sender.send(Ok(partial.clone())).await.unwrap();
        assert_eq!(output.next().await.unwrap().unwrap(), partial);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), output.next())
                .await
                .is_err()
        );

        let remainder = Bytes::from_static(b"fixture-encrypted\"}}\n\n");
        sender.send(Ok(remainder.clone())).await.unwrap();
        assert_eq!(output.next().await.unwrap().unwrap(), remainder);
        assert_eq!(output.next().await.unwrap().unwrap(), STREAM_KEEPALIVE);

        let terminal = Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fixture\",\"status\":\"completed\"}}\n\n");
        sender.send(Ok(terminal.clone())).await.unwrap();
        assert_eq!(output.next().await.unwrap().unwrap(), terminal);
        assert!(
            output.next().await.is_none(),
            "do not wait for transport EOF or emit more keepalives"
        );
    }

    #[tokio::test]
    async fn compaction_stream_keepalive_does_not_mask_upstream_failure() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.path().join("config.json"));
        store.load().expect("initialize config");
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let source = stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (chunk, receiver))
        });
        let state = ResponsesSseObserverState::new(store, "p".into(), "request-failure".into());
        let mut output = responses_sse_observer_stream_with_keepalive(
            Box::pin(source),
            state,
            Duration::from_millis(10),
        );
        assert_eq!(output.next().await.unwrap().unwrap(), STREAM_KEEPALIVE);
        sender
            .send(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture timeout",
            )))
            .await
            .unwrap();
        let failure = output.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&failure).contains("response.failed"));
        assert!(!String::from_utf8_lossy(&failure).contains("response.completed"));
        assert!(output.next().await.is_none());
    }

    #[tokio::test]
    async fn compaction_stream_keepalive_does_not_reset_upstream_idle_timeout() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.path().join("config.json"));
        store.load().expect("initialize config");
        let source = idle_timeout_stream_with_timeout(
            Box::pin(stream::pending()),
            Duration::from_millis(50),
        );
        let state = ResponsesSseObserverState::new(store, "p".into(), "request-idle".into());
        let output =
            responses_sse_observer_stream_with_keepalive(source, state, Duration::from_millis(5));
        let chunks = tokio::time::timeout(Duration::from_secs(1), output.collect::<Vec<_>>())
            .await
            .expect("local keepalives must not keep a dead upstream alive");
        assert!(chunks
            .iter()
            .any(|chunk| chunk.as_ref().unwrap() == STREAM_KEEPALIVE));
        let last = String::from_utf8_lossy(chunks.last().unwrap().as_ref().unwrap());
        assert!(last.contains("response.failed"));
        assert!(!last.contains("response.completed"));
    }

    #[test]
    fn direct_responses_observer_disables_inspection_after_a_frame_overflow() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.keep().join("config.json"));
        store.load().expect("initialize config");
        let mut state = ResponsesSseObserverState::new(
            store.clone(),
            "official".to_string(),
            "request-overflow".to_string(),
        )
        .with_frame_limit(64);

        state.push_chunk(&[b'x'; 64]);
        state.finish_stream();

        assert!(state.inspection_disabled);
        assert!(state.buffer.is_empty());
        assert!(state.pending.is_empty());
        assert!(!store
            .load()
            .expect("config")
            .health
            .contains_key("official"));
    }

    #[test]
    fn direct_responses_sse_observer_accepts_terminal_event_across_chunks() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ConfigStore::new(temp.keep().join("config.json"));
        store.load().expect("initialize config");
        let mut state = ResponsesSseObserverState::new(
            store.clone(),
            "official".to_string(),
            "request-2".to_string(),
        );
        let event =
            br#"data: {"type":"response.completed","response":{"id":"resp_2","status":"completed"}}

"#;
        let split = event.len() / 2;
        state.push_chunk(&event[..split]);
        state.push_chunk(&event[split..]);
        state.finish_stream();

        assert!(state.pending.is_empty());
        assert!(state.terminal);
        assert!(!store
            .load()
            .expect("config")
            .health
            .contains_key("official"));
    }

    #[test]
    fn chat_sse_transform_restores_custom_and_tool_search_calls() {
        let context = ChatToolContext::from_request(&json!({
            "tools": [
                {"type":"custom","name":"apply_patch"},
                {"type":"tool_search"}
            ]
        }));
        let mut state = ChatSseTransformState::new("p".to_string(), context, Vec::new());
        state.push_chunk(
            br#"data: {"id":"chatcmpl_tools","model":"gpt-5.4","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_custom","type":"function","function":{"name":"apply_patch","arguments":"{\"input\":\"patch\"}"}},{"index":1,"id":"call_search","type":"function","function":{"name":"tool_search","arguments":"{\"query\":\"gmail\"}"}}]},"finish_reason":"tool_calls"}]}

"#,
        );
        state.push_chunk(
            br#"data: {"id":"chatcmpl_tools","model":"gpt-5.4","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}

"#,
        );
        state.push_chunk(
            br#"data: [DONE]

"#,
        );
        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();

        assert!(output.contains("response.custom_tool_call_input.done"));
        assert!(output.contains("\"type\":\"custom_tool_call\""));
        assert!(output.contains("\"type\":\"tool_search_call\""));
        assert!(output.contains("\"query\":\"gmail\""));
        assert!(output.contains("\"input_tokens\":12"));
        assert!(output.contains("response.completed"));
    }

    #[test]
    fn chat_sse_transform_preserves_late_tool_identity_and_sparse_order() {
        let mut state = ChatSseTransformState::default();
        state.push_chunk(
            br#"data: {"id":"chatcmpl_sparse","choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"tool_b","arguments":"{\"b\":"}},{"index":2,"id":"call_c","function":{"name":"tool_c","arguments":"{}"}}]}}]}

"#,
        );
        state.push_chunk(
            br#"data: {"id":"chatcmpl_sparse","choices":[{"delta":{"tool_calls":[{"index":1,"id":"","function":{"name":"","arguments":"1}"}},{"index":0,"function":{"name":"","arguments":"{}"}}]}}]}

"#,
        );
        state.push_chunk(
            br#"data: {"id":"chatcmpl_sparse","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"tool_a","arguments":""}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#,
        );
        let output = state
            .pending
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect::<String>();
        let tool_a = output.find("\"name\":\"tool_a\"").expect("tool a");
        let tool_b = output.find("\"name\":\"tool_b\"").expect("tool b");
        let tool_c = output.find("\"name\":\"tool_c\"").expect("tool c");
        assert!(tool_a < tool_b && tool_b < tool_c);
        assert!(output.contains("{\\\"b\\\":1}"));
        assert!(!output.contains("\"output_index\":4"));
    }

    #[test]
    fn official_codex_url_preserves_the_real_client_version() {
        let provider = ProviderConfig {
            id: "p".to_string(),
            name: "Provider".to_string(),
            kind: ProviderKind::OfficialCodex,
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            websocket_url: None,
            auth_ref: None,
            direct_auth_ref: None,
            model_map: BTreeMap::new(),
            priority: 0,
            enabled: true,
            refresh_interval_seconds: default_refresh_interval_seconds(),
            account: None,
        };
        let uri: Uri = "/v1/models?foo=bar&client_version=0.153.4"
            .parse()
            .expect("uri");
        assert_eq!(
            upstream_url(&provider, &uri),
            "https://chatgpt.com/backend-api/codex/models?foo=bar&client_version=0.153.4"
        );
    }

    #[test]
    fn missing_chat_response_id_uses_stable_semantic_hash() {
        let response = json!({
            "model": "gpt-test",
            "choices": [{"message": {"role": "assistant", "content": "same"}}]
        });
        let first = chat_json_to_responses_json(response.clone(), &ChatToolContext::default());
        let second = chat_json_to_responses_json(response, &ChatToolContext::default());
        let first_id = first.get("id").and_then(Value::as_str).expect("first id");
        assert_eq!(second.get("id").and_then(Value::as_str), Some(first_id));
        assert!(first_id.starts_with("resp_cc_"));
    }
    #[tokio::test]
    async fn plan_incomplete_is_replaced_before_the_client_sees_a_terminal() {
        for terminal in ["response.incomplete", "response.done"] {
            let dir = tempfile::tempdir().unwrap();
            let store = ConfigStore::new(dir.path().join("config.json"));
            let mut state =
                ResponsesSseObserverState::new(store, "plan".into(), "request-plan".into());
            state.strict_plan = true;
            let upstream: ResponseByteStream = Box::pin(stream::iter([Ok(Bytes::from(format!(
                "data: {{\"type\":\"{terminal}\",\"response\":{{\"status\":\"incomplete\"}}}}\n\n"
            )))]));
            let chunks = responses_sse_observer_stream(upstream, state)
                .collect::<Vec<_>>()
                .await;
            let output = chunks
                .into_iter()
                .map(|c| String::from_utf8_lossy(&c.unwrap()).into_owned())
                .collect::<String>();
            assert!(output.contains("response.failed"));
            assert!(!output.contains(terminal));
            assert!(!output.contains("\"type\":\"response.completed\""));
        }
    }

    #[test]
    fn chat_tool_calls_are_not_truncated_at_the_old_item_count() {
        let mut state = ChatSseTransformState::default();
        for index in 0..600 {
            assert!(state.append_tool_call_delta(&json!({"index":index,"id":format!("call-{index}"),"function":{"name":"fixture","arguments":"{}"}})));
        }
        assert_eq!(state.tools.len(), 600);
    }
}
