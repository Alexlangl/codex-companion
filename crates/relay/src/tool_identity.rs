use crate::upstream::{next_sse_block_boundary, ResponseByteStream, MAX_SSE_FRAME_BYTES};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// Recover declared collaboration namespaces and tool fields seen earlier in
/// this response. Opaque tool payloads stay intact.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolIdentity {
    names: BTreeSet<String>,
    flat_names: BTreeSet<String>,
    has_tools: bool,
    call_fields: Arc<Mutex<CallFields>>,
    plan_search: Option<std::sync::Arc<std::sync::Mutex<crate::plan_tool_search::SearchRestore>>>,
}

impl ToolIdentity {
    pub(crate) fn from_request(body: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Self::default();
        };
        let mut context = Self::default();
        context.read_tools(&value);
        context
    }

    pub(crate) fn disable_plan_search(&mut self) {
        self.plan_search = None;
    }
    pub(crate) fn enable_plan_search(&mut self, body: &[u8]) {
        if self.plan_search.is_some() {
            return;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(body) {
            self.plan_search = crate::plan_tool_search::SearchRestore::from_request(&value)
                .map(|context| std::sync::Arc::new(std::sync::Mutex::new(context)));
        }
    }

    fn read_tools(&mut self, value: &Value) {
        for field in ["response", "session"] {
            if let Some(nested) = value.get(field).filter(|v| v.is_object()) {
                self.read_tools(nested);
            }
        }
        for tool in value
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.has_tools |= matches!(
                tool["type"].as_str(),
                Some("function" | "custom" | "namespace" | "tool_search")
            );
            match tool["type"].as_str() {
                Some("namespace") if tool["name"] == "collaboration" => {
                    for child in tool["tools"].as_array().into_iter().flatten() {
                        if matches!(child["type"].as_str(), Some("function" | "custom")) {
                            if let Some(name) = child["name"].as_str().filter(|n| !n.is_empty()) {
                                self.names.insert(name.to_owned());
                            }
                        }
                    }
                }
                Some("function" | "custom") => {
                    if let Some(name) = tool["name"].as_str() {
                        self.flat_names.insert(name.to_owned());
                    }
                }
                _ => {}
            }
        }
        for item in value
            .get("input")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if item["type"] == "additional_tools" {
                self.read_tools(item);
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.has_tools && self.names.is_empty() && self.plan_search.is_none()
    }

    pub(crate) fn restore_json(&self, body: Bytes) -> Bytes {
        if self.is_empty() {
            return body;
        }
        let Ok(mut value) = serde_json::from_slice(&body) else {
            return body;
        };
        if !self.restore(&mut value) {
            return body;
        }
        Bytes::from(value.to_string())
    }

    fn restore_frame(&self, frame: Bytes) -> Bytes {
        let Ok(text) = std::str::from_utf8(&frame) else {
            return frame;
        };
        let lines: Vec<_> = text
            .split(['\r', '\n'])
            .filter(|line| !line.is_empty())
            .collect();
        let data = lines
            .iter()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|line| line.strip_prefix(' ').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let Ok(mut value) = serde_json::from_str(&data) else {
            return frame;
        };
        if !self.restore(&mut value) {
            return frame;
        }
        let mut result = String::new();
        let mut wrote_data = false;
        for line in lines {
            if line.starts_with("data:") {
                if wrote_data {
                    continue;
                }
                result.push_str("data: ");
                result.push_str(&value.to_string());
                wrote_data = true;
            } else if line.starts_with("event:") {
                result.push_str("event: ");
                result.push_str(value["type"].as_str().unwrap_or("message"));
            } else {
                result.push_str(line);
            }
            result.push('\n');
        }
        result.push('\n');
        Bytes::from(result)
    }

    pub(crate) fn restore_stream(self, upstream: ResponseByteStream) -> ResponseByteStream {
        if self.is_empty() {
            return upstream;
        }
        Box::pin(stream::unfold(
            (self, upstream, Vec::new(), false, false),
            |(identity, mut upstream, mut buffer, mut finished, mut opaque)| async move {
                loop {
                    if !opaque {
                        if let Some(boundary) = next_sse_block_boundary(&buffer, finished) {
                            let tail = buffer.split_off(boundary.drain_len);
                            let frame = Bytes::from(std::mem::replace(&mut buffer, tail));
                            let frame = if boundary.block_end < MAX_SSE_FRAME_BYTES {
                                identity.restore_frame(frame)
                            } else {
                                frame
                            };
                            return Some((
                                Ok(frame),
                                (identity, upstream, buffer, finished, opaque),
                            ));
                        }
                        if buffer.len() >= MAX_SSE_FRAME_BYTES {
                            // Keep the existing oversized-frame passthrough contract.
                            opaque = true;
                        }
                    }
                    if (finished || opaque) && !buffer.is_empty() {
                        let frame = Bytes::from(std::mem::take(&mut buffer));
                        let frame = if opaque {
                            frame
                        } else {
                            identity.restore_frame(frame)
                        };
                        return Some((Ok(frame), (identity, upstream, buffer, finished, opaque)));
                    }
                    if finished {
                        return None;
                    }
                    match upstream.next().await {
                        Some(Ok(chunk)) if opaque => {
                            return Some((
                                Ok(chunk),
                                (identity, upstream, buffer, finished, opaque),
                            ))
                        }
                        Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                        Some(Err(error)) => {
                            // Flush any partial frame before reporting the transport error.
                            let error_stream = stream::once(async move { Err(error) });
                            upstream = Box::pin(error_stream);
                            if !buffer.is_empty() {
                                return Some((
                                    Ok(Bytes::from(std::mem::take(&mut buffer))),
                                    (identity, upstream, buffer, false, true),
                                ));
                            }
                            return upstream
                                .next()
                                .await
                                .map(|error| (error, (identity, upstream, buffer, true, opaque)));
                        }
                        None => finished = true,
                    }
                }
            },
        ))
    }

    pub(crate) fn restore(&self, value: &mut Value) -> bool {
        let fields_changed = self.has_tools
            && self
                .call_fields
                .lock()
                .is_ok_and(|mut fields| fields.restore(value));
        let search_changed = self.plan_search.as_ref().is_some_and(|context| {
            context
                .lock()
                .is_ok_and(|mut context| context.restore(value))
        });
        self.restore_identity(value) || search_changed || fields_changed
    }

    fn restore_identity(&self, value: &mut Value) -> bool {
        match value.get("type").and_then(Value::as_str) {
            Some("function_call" | "custom_tool_call") => {
                let Some(name) = value["name"].as_str() else {
                    return false;
                };
                if self.flat_names.contains(name)
                    || value
                        .get("namespace")
                        .and_then(Value::as_str)
                        .is_some_and(|n| {
                            !matches!(n, "" | "collaboration" | "collaboration-optimize")
                        })
                {
                    return false;
                }
                let canonical = [
                    "collaboration-optimize__",
                    "collaboration-optimize.",
                    "collaboration__",
                    "collaboration.",
                ]
                .into_iter()
                .find_map(|prefix| name.strip_prefix(prefix))
                .or_else(|| (value["namespace"] == "collaboration-optimize").then_some(name));
                let Some(name) = canonical
                    .filter(|n| self.names.contains(*n))
                    .map(str::to_owned)
                else {
                    return false;
                };
                if self.flat_names.contains(&format!("collaboration__{name}")) {
                    return false;
                }
                value["name"] = json!(name);
                value["namespace"] = json!("collaboration");
                true
            }
            Some("response.output_item.added" | "response.output_item.done") => value
                .get_mut("item")
                .is_some_and(|item| self.restore_identity(item)),
            Some(
                "response.completed"
                | "response.incomplete"
                | "response.created"
                | "response.in_progress",
            ) => value
                .get_mut("response")
                .is_some_and(|response| self.restore_identity(response)),
            _ if value["object"] == "response" => {
                let mut changed = false;
                for item in value
                    .get_mut("output")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    changed |= self.restore_identity(item);
                }
                changed
            }
            _ => false,
        }
    }
}

// Several gateways omit function identities in done/terminal frames. Recover
// only fields established by the same request's added item; never infer from
// arguments or from a different request, and never overwrite a nonempty value.
#[derive(Debug, Default)]
struct CallFields {
    items: BTreeMap<String, Value>,
    indices: BTreeMap<u64, String>,
    arguments: BTreeMap<String, (String, Option<u64>)>,
    argument_bytes: usize,
    discarded_arguments: BTreeSet<String>,
}
impl CallFields {
    fn restore(&mut self, value: &mut Value) -> bool {
        match value["type"].as_str() {
            Some("response.function_call_arguments.delta") => {
                let id = self.argument_id(value);
                if let (Some(id), Some(delta)) = (id, value["delta"].as_str()) {
                    if self.discarded_arguments.contains(&id) {
                        return false;
                    }
                    let sequence = value["sequence_number"].as_u64();
                    let entry = self.arguments.entry(id.clone()).or_default();
                    if sequence
                        .zip(entry.1)
                        .is_some_and(|(next, previous)| next <= previous)
                    {
                        return false;
                    }
                    if self.argument_bytes.saturating_add(delta.len()) > 4 * 1024 * 1024 {
                        self.argument_bytes = self.argument_bytes.saturating_sub(entry.0.len());
                        self.arguments.remove(&id);
                        self.discarded_arguments.insert(id);
                        return false;
                    }
                    entry.0.push_str(delta);
                    entry.1 = sequence.or(entry.1);
                    self.argument_bytes += delta.len();
                }
                false
            }
            Some("response.function_call_arguments.done") => {
                let id = self.argument_id(value);
                if let (Some(id), Some(text)) =
                    (&id, value["arguments"].as_str().filter(|s| !s.is_empty()))
                {
                    if let Some((old, _)) = self.arguments.remove(id) {
                        self.argument_bytes = self.argument_bytes.saturating_sub(old.len());
                    }
                    if self.argument_bytes.saturating_add(text.len()) <= 4 * 1024 * 1024
                        && serde_json::from_str::<Value>(text).is_ok()
                    {
                        self.arguments.insert(id.clone(), (text.into(), None));
                        self.argument_bytes += text.len();
                    } else {
                        self.discarded_arguments.insert(id.clone());
                    }
                    return false;
                }
                id.as_deref()
                    .is_some_and(|id| self.restore_arguments(value, id))
            }
            Some("response.output_item.added" | "response.output_item.done") => {
                let added = value["type"] == "response.output_item.added";
                let index = value["output_index"].as_u64();
                self.item(&mut value["item"], index, added)
            }
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                self.response(&mut value["response"])
            }
            _ if value["object"] == "response" => self.response(value),
            _ => false,
        }
    }
    fn argument_id(&self, value: &Value) -> Option<String> {
        let id = value["item_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                value["output_index"]
                    .as_u64()
                    .and_then(|i| self.indices.get(&i).cloned())
            })?;
        (self
            .items
            .get(&id)
            .is_some_and(|v| v["type"] == "function_call"))
        .then_some(id)
    }
    fn restore_arguments(&self, value: &mut Value, id: &str) -> bool {
        if !value
            .get("arguments")
            .is_none_or(|v| v.is_null() || v.as_str() == Some(""))
        {
            return false;
        }
        let Some((text, _)) = self.arguments.get(id) else {
            return false;
        };
        // A truncated or malformed delta is not a usable tool invocation.
        if serde_json::from_str::<Value>(text).is_err() {
            return false;
        }
        value["arguments"] = json!(text);
        true
    }
    fn response(&mut self, value: &mut Value) -> bool {
        let mut changed = false;
        for (index, item) in value
            .get_mut("output")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .enumerate()
        {
            changed |= self.item(item, Some(index as u64), false);
        }
        changed
    }
    fn item(&mut self, item: &mut Value, index: Option<u64>, added: bool) -> bool {
        if !matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call")
        ) {
            return false;
        }
        let id = item["id"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        if added {
            let Some(id) = id else {
                return false;
            };
            if self.items.len() >= 4096 || self.items.contains_key(&id) {
                return false;
            }
            let fields = json!({"type":item["type"],"name":item["name"],"call_id":item["call_id"],"namespace":item.get("namespace")});
            self.items.insert(id.clone(), fields);
            if let Some(index) = index {
                self.indices.entry(index).or_insert(id);
            }
            return false;
        }
        let key = id
            .as_ref()
            .or_else(|| index.and_then(|index| self.indices.get(&index)));
        let Some(cached) = key.and_then(|key| self.items.get(key)) else {
            return false;
        };
        if item["type"] != cached["type"] {
            return false;
        }
        // A disagreement means this is not the same call; do not splice identities.
        for field in ["name", "call_id", "namespace"] {
            if let Some(current) = item[field].as_str().filter(|v| !v.is_empty()) {
                if cached[field]
                    .as_str()
                    .is_some_and(|expected| !expected.is_empty() && current != expected)
                {
                    return false;
                }
            }
        }
        let mut changed = false;
        for field in ["name", "call_id", "namespace"] {
            if item
                .get(field)
                .is_none_or(|v| v.is_null() || v.as_str() == Some(""))
            {
                if let Some(text) = cached[field].as_str().filter(|v| !v.is_empty()) {
                    item[field] = json!(text);
                    changed = true;
                }
            }
        }
        if item["type"] == "function_call" {
            if let Some(key) = key {
                changed |= self.restore_arguments(item, key);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tool_done_recovers_only_complete_matching_arguments() {
        let identity =
            ToolIdentity::from_request(br#"{"tools":[{"type":"function","name":"read"}]}"#);
        identity.restore(&mut json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"i","call_id":"c","name":"read","arguments":""}}));
        for (sequence, delta) in [(1, "{\"path\":"), (1, "duplicate"), (2, "\"test\"}")] {
            identity.restore(&mut json!({"type":"response.function_call_arguments.delta","item_id":"i","sequence_number":sequence,"delta":delta}));
        }
        let mut done =
            json!({"type":"response.function_call_arguments.done","item_id":"i","arguments":""});
        assert!(identity.restore(&mut done));
        assert_eq!(done["arguments"], "{\"path\":\"test\"}");
        let mut other = json!({"type":"response.function_call_arguments.done","item_id":"other","arguments":""});
        assert!(!identity.restore(&mut other));
        let mut authoritative = json!({"type":"response.function_call_arguments.done","item_id":"i","arguments":"{\"path\":\"final\"}"});
        assert!(!identity.restore(&mut authoritative));
        let mut terminal = json!({"type":"response.output_item.done","item":{"type":"function_call","id":"i","arguments":""}});
        assert!(identity.restore(&mut terminal));
        assert_eq!(terminal["item"]["arguments"], "{\"path\":\"final\"}");
    }

    #[test]
    fn fills_missing_terminal_tool_fields_without_crossing_call_identities() {
        let identity = ToolIdentity::from_request(
            json!({"tools":[{"type":"function","name":"read"}]})
                .to_string()
                .as_bytes(),
        );
        let mut added = json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_one","type":"function_call","name":"read","call_id":"call_one","arguments":""}});
        assert!(!identity.restore(&mut added));
        let mut done = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_one","type":"function_call","name":"","call_id":"","arguments":"{\"file\":\"a\"}"}});
        assert!(identity.restore(&mut done));
        assert_eq!(done["item"]["name"], "read");
        assert_eq!(done["item"]["call_id"], "call_one");
        assert_eq!(done["item"]["arguments"], "{\"file\":\"a\"}");
        let mut other = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_other","type":"function_call","name":"","call_id":""}});
        assert!(!identity.restore(&mut other));
        let mut conflict = json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_one","type":"function_call","name":"different","call_id":""}});
        assert!(!identity.restore(&mut conflict));
        let mut terminal = json!({"type":"response.completed","response":{"object":"response","output":[{"id":"fc_one","type":"function_call","arguments":"{}"}]}});
        assert!(identity.restore(&mut terminal));
        assert_eq!(terminal["response"]["output"][0]["call_id"], "call_one");
        let fresh = ToolIdentity::from_request(
            json!({"tools":[{"type":"function","name":"read"}]})
                .to_string()
                .as_bytes(),
        );
        assert!(!fresh.restore(&mut other));
    }

    #[tokio::test]
    async fn restores_fragmented_sse_and_terminal_response_without_touching_payloads() {
        let identity = ToolIdentity::from_request(json!({"tools":[{
            "type":"namespace","name":"collaboration","tools":[{"type":"function","name":"wait_agent"}]
        }]}).to_string().as_bytes());
        let item = json!({"type":"function_call","name":"collaboration-optimize__wait_agent",
            "arguments":"{\"name\":\"collaboration-optimize__wait_agent\"}","call_id":"fixture"});
        let terminal = json!({"type":"response.completed","response":{"object":"response","status":"completed","output":[item]}});
        let wire = format!("id: fixture\r\nevent: response.output_item.added\r\ndata: {}\r\n\r\n: ping\n\ndata: {}\n\n",
            json!({"type":"response.output_item.added","item":item}), terminal);
        let chunks: Vec<_> = wire
            .as_bytes()
            .chunks(7)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let mut output = identity.restore_stream(Box::pin(stream::iter(chunks)));
        let mut frames = Vec::new();
        while let Some(frame) = output.next().await {
            frames.push(frame.unwrap());
        }
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1], ": ping\n\n");
        for (frame, field) in [(&frames[0], "/item"), (&frames[2], "/response/output/0")] {
            let text = std::str::from_utf8(frame).unwrap();
            let data = text
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let value: Value = serde_json::from_str(data).unwrap();
            let restored = value.pointer(field).unwrap();
            assert_eq!(restored["name"], "wait_agent");
            assert_eq!(restored["namespace"], "collaboration");
            assert_eq!(restored["arguments"], item["arguments"]);
            assert_eq!(restored["call_id"], item["call_id"]);
        }
        assert!(std::str::from_utf8(&frames[0])
            .unwrap()
            .starts_with("id: fixture\nevent: response.output_item.added\n"));
    }

    #[test]
    fn restores_declared_collaboration_calls_and_preserves_opaque_payloads() {
        let context = ToolIdentity::from_request(
            json!({"tools":[{
            "type":"namespace","name":"collaboration","tools":[
                {"type":"function","name":"spawn_agent"},
                {"type":"function","name":"wait_agent"}]}]})
            .to_string()
            .as_bytes(),
        );
        for name in [
            "collaboration-optimize__wait_agent",
            "collaboration-optimize.wait_agent",
            "collaboration__wait_agent",
        ] {
            let original = json!({"type":"function_call","name":name,"id":"fc_fixture", "call_id":"call_fixture",
                "arguments":"{\"name\":\"collaboration__opaque\"}","input":{"type":"function_call","name":name}});
            for event in ["response.output_item.added", "response.output_item.done"] {
                let mut value = json!({"type":event,"item":original});
                assert!(context.restore(&mut value));
                assert_eq!(value["item"]["name"], "wait_agent");
                assert_eq!(value["item"]["namespace"], "collaboration");
                for field in ["id", "call_id", "arguments", "input"] {
                    assert_eq!(value["item"][field], original[field]);
                }
            }
            let mut response = json!({"object":"response","output":[original]});
            assert!(context.restore(&mut response));
            assert_eq!(response["output"][0]["name"], "wait_agent");
        }
    }

    #[test]
    fn does_not_rewrite_conflicting_undeclared_or_other_namespace_calls() {
        let context = ToolIdentity::from_request(json!({"tools":[
            {"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"wait_agent"}]},
            {"type":"function","name":"collaboration__wait_agent"}
        ]}).to_string().as_bytes());
        for mut value in [
            json!({"type":"function_call","name":"collaboration__wait_agent"}),
            json!({"type":"function_call","name":"collaboration-optimize__wait_agent"}),
            json!({"type":"function_call","name":"collaboration-optimize__unknown"}),
            json!({"type":"function_call","name":"collaboration-optimize__wait_agent","namespace":"other"}),
            json!({"type":"function_call_output","output":{"type":"function_call","name":"collaboration-optimize__wait_agent"}}),
        ] {
            let original = value.clone();
            assert!(!context.restore(&mut value));
            assert_eq!(value, original);
        }
    }
}
