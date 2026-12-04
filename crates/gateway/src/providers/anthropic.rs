//! Anthropic Messages API translation (request, response and SSE stream).

use super::*;
use crate::types::{message_text, unix_now, Usage};
use serde_json::{json, Map};
use std::collections::HashMap;

pub struct Anthropic {
    pub(crate) c: Common,
}

const VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u64 = 4096;

fn bad(msg: impl Into<String>) -> UpstreamError {
    UpstreamError::status(400, msg)
}

fn push_msg(msgs: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = msgs.last_mut() {
        if last["role"] == role {
            if let Some(arr) = last["content"].as_array_mut() {
                arr.extend(blocks);
                return;
            }
        }
    }
    msgs.push(json!({"role": role, "content": blocks}));
}

fn user_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) if !s.is_empty() => vec![json!({"type":"text","text":s})],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => p.get("text").map(|t| json!({"type":"text","text":t})),
                Some("image_url") => {
                    let url = p.pointer("/image_url/url").and_then(Value::as_str)?;
                    if let Some(rest) = url.strip_prefix("data:") {
                        let (meta, data) = rest.split_once(',')?;
                        let mime = meta.split(';').next().unwrap_or("image/png");
                        Some(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
                    } else {
                        Some(json!({"type":"image","source":{"type":"url","url":url}}))
                    }
                }
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

/// Translate an OpenAI chat request into an Anthropic Messages request body.
pub fn to_request(req: &ChatRequest, model: &str) -> Result<Value, UpstreamError> {
    let mut system: Vec<String> = Vec::new();
    let mut msgs: Vec<Value> = Vec::new();
    for m in &req.messages {
        match m.get("role").and_then(Value::as_str).unwrap_or("") {
            "system" | "developer" => system.push(message_text(m)),
            "user" => push_msg(&mut msgs, "user", user_blocks(m.get("content"))),
            "assistant" => {
                let mut blocks = user_blocks(m.get("content"));
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let args = c
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        let input: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({}));
                        blocks.push(json!({
                            "type":"tool_use",
                            "id": c.get("id").cloned().unwrap_or(Value::Null),
                            "name": c.pointer("/function/name").cloned().unwrap_or(Value::Null),
                            "input": input,
                        }));
                    }
                }
                push_msg(&mut msgs, "assistant", blocks);
            }
            "tool" => push_msg(
                &mut msgs,
                "user",
                vec![json!({
                    "type":"tool_result",
                    "tool_use_id": m.get("tool_call_id").cloned().unwrap_or(Value::Null),
                    "content": message_text(m),
                })],
            ),
            _ => {}
        }
    }
    if msgs.is_empty() {
        return Err(bad("at least one user message is required"));
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert(
        "max_tokens".into(),
        json!(req.output_cap().unwrap_or(DEFAULT_MAX_TOKENS)),
    );
    body.insert("messages".into(), Value::Array(msgs));
    if !system.is_empty() {
        body.insert("system".into(), json!(system.join("\n\n")));
    }
    if req.stream {
        body.insert("stream".into(), json!(true));
    }
    if let Some(t) = req.temperature {
        body.insert("temperature".into(), json!(t.clamp(0.0, 1.0)));
    }
    if let Some(p) = req.top_p {
        body.insert("top_p".into(), json!(p));
    }
    match &req.stop {
        Some(Value::String(s)) => {
            body.insert("stop_sequences".into(), json!([s]));
        }
        Some(Value::Array(a)) if !a.is_empty() => {
            body.insert("stop_sequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    let tools_disabled = req.tool_choice.as_ref().and_then(Value::as_str) == Some("none");
    if let Some(tools) = req
        .tools
        .as_ref()
        .and_then(Value::as_array)
        .filter(|_| !tools_disabled)
    {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                Some(json!({
                    "name": f.get("name")?,
                    "description": f.get("description").cloned().unwrap_or(json!("")),
                    "input_schema": f.get("parameters").cloned().unwrap_or(json!({"type":"object","properties":{}})),
                }))
            })
            .collect();
        if !converted.is_empty() {
            body.insert("tools".into(), Value::Array(converted));
            match &req.tool_choice {
                Some(Value::String(s)) if s == "required" => {
                    body.insert("tool_choice".into(), json!({"type":"any"}));
                }
                Some(Value::Object(o)) => {
                    if let Some(n) = o.get("function").and_then(|f| f.get("name")) {
                        body.insert("tool_choice".into(), json!({"type":"tool","name":n}));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(Value::Object(body))
}

pub fn map_stop_reason(r: Option<&str>) -> &'static str {
    match r {
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

fn usage_of(u: &Value) -> (u64, u64) {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    (
        g("input_tokens") + g("cache_creation_input_tokens") + g("cache_read_input_tokens"),
        g("output_tokens"),
    )
}

/// Translate a non-streaming Anthropic response into a `chat.completion`.
pub fn to_response(v: &Value, requested_model: &str) -> Result<Value, UpstreamError> {
    let blocks = v.get("content").and_then(Value::as_array).ok_or_else(|| {
        UpstreamError::new(ErrorKind::Protocol, "anthropic response missing content")
    })?;
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => text.push_str(b.get("text").and_then(Value::as_str).unwrap_or("")),
            Some("tool_use") => calls.push(json!({
                "id": b.get("id"),
                "type": "function",
                "function": {"name": b.get("name"), "arguments": b.get("input").cloned().unwrap_or(json!({})).to_string()},
            })),
            _ => {}
        }
    }
    let mut msg = json!({"role":"assistant","content": if text.is_empty() && !calls.is_empty() { Value::Null } else { json!(text) }});
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
    }
    let (p, c) = usage_of(v.get("usage").unwrap_or(&Value::Null));
    let id = v.get("id").and_then(Value::as_str).unwrap_or("0");
    Ok(json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion",
        "created": unix_now(),
        "model": v.get("model").and_then(Value::as_str).unwrap_or(requested_model),
        "choices": [{"index":0,"message":msg,"finish_reason":map_stop_reason(v.get("stop_reason").and_then(Value::as_str))}],
        "usage": Usage::new(p, c).to_value(),
    }))
}

/// Stateful translator for the Anthropic SSE event stream.
pub struct StreamTranslator {
    id: String,
    model: String,
    created: u64,
    tool_index: HashMap<u64, u64>,
    next_tool: u64,
    input_tokens: u64,
    output_tokens: u64,
    started: bool,
    done: bool,
}

impl StreamTranslator {
    pub fn new(requested_model: &str) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            model: requested_model.to_string(),
            created: unix_now(),
            tool_index: HashMap::new(),
            next_tool: 0,
            input_tokens: 0,
            output_tokens: 0,
            started: false,
            done: false,
        }
    }

    fn emit(&self, delta: Value, finish: Option<&str>) -> String {
        chunk(&self.id, &self.model, self.created, delta, finish)
    }

    pub fn handle(&mut self, event: &str, data: &Value) -> Result<Vec<String>, UpstreamError> {
        let mut out = Vec::new();
        match event {
            "message_start" => {
                let m = data.get("message").unwrap_or(&Value::Null);
                if let Some(id) = m.get("id").and_then(Value::as_str) {
                    self.id = format!("chatcmpl-{id}");
                }
                if let Some(model) = m.get("model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                if let Some(u) = m.get("usage") {
                    let (p, c) = usage_of(u);
                    self.input_tokens = p;
                    self.output_tokens = c;
                }
                self.started = true;
                out.push(self.emit(json!({"role":"assistant","content":""}), None));
            }
            "content_block_start" => {
                let block = data.get("content_block").unwrap_or(&Value::Null);
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let idx = data.get("index").and_then(Value::as_u64).unwrap_or(0);
                    let t = self.next_tool;
                    self.next_tool += 1;
                    self.tool_index.insert(idx, t);
                    out.push(self.emit(
                        json!({"tool_calls":[{"index":t,"id":block.get("id"),"type":"function",
                            "function":{"name":block.get("name"),"arguments":""}}]}),
                        None,
                    ));
                }
            }
            "content_block_delta" => {
                let d = data.get("delta").unwrap_or(&Value::Null);
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let t = d.get("text").and_then(Value::as_str).unwrap_or("");
                        if !t.is_empty() {
                            out.push(self.emit(json!({"content":t}), None));
                        }
                    }
                    Some("input_json_delta") => {
                        let idx = data.get("index").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(t) = self.tool_index.get(&idx) {
                            let args = d.get("partial_json").and_then(Value::as_str).unwrap_or("");
                            out.push(self.emit(
                                json!({"tool_calls":[{"index":t,"function":{"arguments":args}}]}),
                                None,
                            ));
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(u) = data.get("usage") {
                    if let Some(o) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = o;
                    }
                    if let Some(i) = u.get("input_tokens").and_then(Value::as_u64) {
                        if i > 0 {
                            self.input_tokens = i;
                        }
                    }
                }
                let reason = data.pointer("/delta/stop_reason").and_then(Value::as_str);
                out.push(self.emit(json!({}), Some(map_stop_reason(reason))));
            }
            "message_stop" => self.done = true,
            "error" => {
                let ty = data
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let msg = data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("stream error");
                let status = match ty {
                    "overloaded_error" => 529,
                    "rate_limit_error" => 429,
                    "invalid_request_error" => 400,
                    _ => 500,
                };
                return Err(UpstreamError::status(status, format!("{ty}: {msg}")));
            }
            _ => {}
        }
        Ok(out)
    }

    pub fn final_chunks(&mut self) -> Vec<String> {
        if !self.started {
            return vec![];
        }
        vec![usage_chunk(
            &self.id,
            &self.model,
            self.created,
            Usage::new(self.input_tokens, self.output_tokens),
        )]
    }
}

impl Translator for StreamTranslator {
    fn push(&mut self, ev: &SseEvent) -> Result<Vec<String>, UpstreamError> {
        let name = ev.event.as_deref().unwrap_or("");
        if ev.data.trim().is_empty() {
            return Ok(vec![]);
        }
        let data: Value = serde_json::from_str(&ev.data).map_err(|e| {
            UpstreamError::new(ErrorKind::Protocol, format!("bad anthropic event: {e}"))
        })?;
        let name = if name.is_empty() {
            data.get("type").and_then(Value::as_str).unwrap_or("")
        } else {
            name
        };
        let name = name.to_string();
        self.handle(&name, &data)
    }
    fn finish(&mut self) -> Vec<String> {
        self.final_chunks()
    }
    fn is_done(&self) -> bool {
        self.done
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn name(&self) -> &str {
        &self.c.name
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }

    async fn chat(&self, call: &Call<'_>) -> Result<UpstreamBody, UpstreamError> {
        let body = to_request(call.req, call.model)?;
        let mut rb = self
            .c
            .post("/messages", &call.headers)
            .header("anthropic-version", VERSION)
            .json(&body);
        if let Some(k) = &self.c.api_key {
            rb = rb.header("x-api-key", k);
        }
        let resp = send(rb).await?;
        if call.req.stream {
            let mut t = StreamTranslator::new(&call.req.model);
            // Keep the requested alias out of the id; model is replaced by message_start.
            t.model = call.model.to_string();
            return Ok(UpstreamBody::Stream(translate_stream(resp, t)));
        }
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        Ok(UpstreamBody::Complete(to_response(&v, call.model)?))
    }

    async fn embeddings(
        &self,
        _model: &str,
        _body: &Value,
        _headers: HeaderMap,
    ) -> Result<Value, UpstreamError> {
        Err(UpstreamError::status(
            400,
            "anthropic does not provide an embeddings API",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_stream(sse: &str) -> Vec<Value> {
        let mut p = SseParser::new();
        let mut t = StreamTranslator::new("claude");
        let mut out = Vec::new();
        for ev in p.push(sse.as_bytes()) {
            for s in t.push(&ev).unwrap() {
                out.push(serde_json::from_str::<Value>(&s).unwrap());
            }
            if t.is_done() {
                break;
            }
        }
        for s in t.finish() {
            out.push(serde_json::from_str(&s).unwrap());
        }
        for c in &mut out {
            c["created"] = json!(0);
        }
        out
    }

    fn expected(jsonl: &str) -> Vec<Value> {
        jsonl
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn fixture_text_stream() {
        let got = run_stream(include_str!("../../tests/fixtures/anthropic/text.sse"));
        assert_eq!(
            got,
            expected(include_str!(
                "../../tests/fixtures/anthropic/text.expected.jsonl"
            ))
        );
    }

    #[test]
    fn fixture_tool_stream() {
        let got = run_stream(include_str!("../../tests/fixtures/anthropic/tool.sse"));
        assert_eq!(
            got,
            expected(include_str!(
                "../../tests/fixtures/anthropic/tool.expected.jsonl"
            ))
        );
    }

    #[test]
    fn stream_error_event_maps_status() {
        let mut t = StreamTranslator::new("m");
        let e = t
            .handle(
                "error",
                &json!({"error":{"type":"overloaded_error","message":"busy"}}),
            )
            .unwrap_err();
        assert_eq!(e.status, Some(529));
        assert!(e.retryable());
    }

    #[test]
    fn fixture_request_translation() {
        let req: ChatRequest =
            serde_json::from_str(include_str!("../../tests/fixtures/anthropic/request.json"))
                .unwrap();
        let got = to_request(&req, "claude-3-5-haiku-latest").unwrap();
        let want: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/anthropic/request.upstream.json"
        ))
        .unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn response_with_tool_use() {
        let v = json!({"id":"msg_1","model":"claude","stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":2},
            "content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"toolu_1","name":"f","input":{"a":1}}]});
        let r = to_response(&v, "x").unwrap();
        assert_eq!(r["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(
            r["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(r["usage"]["prompt_tokens"], 12);
        assert_eq!(r["usage"]["total_tokens"], 17);
    }

    #[test]
    fn requires_user_message() {
        let req: ChatRequest = serde_json::from_value(
            json!({"model":"m","messages":[{"role":"system","content":"s"}]}),
        )
        .unwrap();
        assert!(to_request(&req, "c").is_err());
    }
}
