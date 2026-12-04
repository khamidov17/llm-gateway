//! Google Gemini generateContent / streamGenerateContent translation.

use super::*;
use crate::types::{message_text, unix_now, Usage};
use serde_json::{json, Map};
use std::collections::HashMap;

pub struct Gemini {
    pub(crate) c: Common,
}

fn bad(msg: impl Into<String>) -> UpstreamError {
    UpstreamError::status(400, msg)
}

fn push_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last["role"] == role {
            if let Some(arr) = last["parts"].as_array_mut() {
                arr.extend(parts);
                return;
            }
        }
    }
    contents.push(json!({"role": role, "parts": parts}));
}

fn content_parts(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) if !s.is_empty() => vec![json!({"text": s})],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => p.get("text").map(|t| json!({"text": t})),
                Some("image_url") => {
                    let url = p.pointer("/image_url/url").and_then(Value::as_str)?;
                    if let Some(rest) = url.strip_prefix("data:") {
                        let (meta, data) = rest.split_once(',')?;
                        let mime = meta.split(';').next().unwrap_or("image/png");
                        Some(json!({"inlineData": {"mimeType": mime, "data": data}}))
                    } else {
                        Some(json!({"fileData": {"fileUri": url}}))
                    }
                }
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

/// Remove JSON-schema keywords Gemini rejects.
fn clean_schema(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for k in ["additionalProperties", "$schema", "strict", "$id"] {
                o.remove(k);
            }
            o.values_mut().for_each(clean_schema);
        }
        Value::Array(a) => a.iter_mut().for_each(clean_schema),
        _ => {}
    }
}

/// Translate an OpenAI chat request into a Gemini request body.
pub fn to_request(req: &ChatRequest) -> Result<Value, UpstreamError> {
    let mut system: Vec<String> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for m in &req.messages {
        match m.get("role").and_then(Value::as_str).unwrap_or("") {
            "system" | "developer" => system.push(message_text(m)),
            "user" => push_content(&mut contents, "user", content_parts(m.get("content"))),
            "assistant" => {
                let mut parts = content_parts(m.get("content"));
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let name = c
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if let Some(id) = c.get("id").and_then(Value::as_str) {
                            call_names.insert(id.to_string(), name.to_string());
                        }
                        let args = c
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}");
                        let args: Value = serde_json::from_str(args).unwrap_or_else(|_| json!({}));
                        parts.push(json!({"functionCall": {"name": name, "args": args}}));
                    }
                }
                push_content(&mut contents, "model", parts);
            }
            "tool" => {
                let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                let name = call_names
                    .get(id)
                    .cloned()
                    .or_else(|| m.get("name").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| id.to_string());
                let text = message_text(m);
                let response = match serde_json::from_str::<Value>(&text) {
                    Ok(v @ Value::Object(_)) => v,
                    _ => json!({"content": text}),
                };
                push_content(
                    &mut contents,
                    "user",
                    vec![json!({"functionResponse": {"name": name, "response": response}})],
                );
            }
            _ => {}
        }
    }
    if contents.is_empty() {
        return Err(bad("at least one user message is required"));
    }
    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));
    if !system.is_empty() {
        body.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": system.join("\n\n")}]}),
        );
    }
    let mut gen = Map::new();
    if let Some(t) = req.temperature {
        gen.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.top_p {
        gen.insert("topP".into(), json!(p));
    }
    if let Some(m) = req.output_cap() {
        gen.insert("maxOutputTokens".into(), json!(m));
    }
    match &req.stop {
        Some(Value::String(s)) => {
            gen.insert("stopSequences".into(), json!([s]));
        }
        Some(Value::Array(a)) if !a.is_empty() => {
            gen.insert("stopSequences".into(), Value::Array(a.clone()));
        }
        _ => {}
    }
    if req
        .extra
        .get("response_format")
        .and_then(|r| r.get("type"))
        .and_then(Value::as_str)
        == Some("json_object")
    {
        gen.insert("responseMimeType".into(), json!("application/json"));
    }
    if !gen.is_empty() {
        body.insert("generationConfig".into(), Value::Object(gen));
    }
    if let Some(tools) = req.tools.as_ref().and_then(Value::as_array) {
        let decls: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                let mut d = json!({"name": f.get("name")?, "description": f.get("description").cloned().unwrap_or(json!(""))});
                if let Some(p) = f.get("parameters") {
                    let mut p = p.clone();
                    clean_schema(&mut p);
                    if p.get("properties").and_then(Value::as_object).is_some_and(|o| !o.is_empty()) {
                        d["parameters"] = p;
                    }
                }
                Some(d)
            })
            .collect();
        if !decls.is_empty() {
            body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
            let cfg = match &req.tool_choice {
                Some(Value::String(s)) if s == "none" => Some(json!({"mode": "NONE"})),
                Some(Value::String(s)) if s == "required" => Some(json!({"mode": "ANY"})),
                Some(Value::Object(o)) => o
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .map(|n| json!({"mode": "ANY", "allowedFunctionNames": [n]})),
                _ => None,
            };
            if let Some(c) = cfg {
                body.insert("toolConfig".into(), json!({"functionCallingConfig": c}));
            }
        }
    }
    Ok(Value::Object(body))
}

pub fn map_finish(reason: Option<&str>, has_tool_calls: bool) -> &'static str {
    match reason {
        Some("MAX_TOKENS") => "length",
        Some(
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
        ) => "content_filter",
        _ if has_tool_calls => "tool_calls",
        _ => "stop",
    }
}

fn usage_of(v: &Value) -> Option<Usage> {
    let u = v.get("usageMetadata")?;
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(Usage::new(
        g("promptTokenCount"),
        g("candidatesTokenCount") + g("thoughtsTokenCount"),
    ))
}

/// Extract (text, tool calls) from candidate parts; thought parts are dropped.
fn parts_to_message(parts: &[Value], next_call: &mut u64) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut calls = Vec::new();
    for p in parts {
        if p.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(t) = p.get("text").and_then(Value::as_str) {
            text.push_str(t);
        } else if let Some(fc) = p.get("functionCall") {
            let idx = *next_call;
            *next_call += 1;
            calls.push(json!({
                "index": idx,
                "id": format!("call_{idx}"),
                "type": "function",
                "function": {"name": fc.get("name"), "arguments": fc.get("args").cloned().unwrap_or(json!({})).to_string()},
            }));
        }
    }
    (text, calls)
}

/// Translate a non-streaming generateContent response.
pub fn to_response(v: &Value, model: &str) -> Result<Value, UpstreamError> {
    let cand = v.get("candidates").and_then(|c| c.get(0));
    let (text, calls, finish) = match cand {
        Some(c) => {
            let parts = c
                .pointer("/content/parts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut n = 0;
            let (t, calls) = parts_to_message(&parts, &mut n);
            let f = map_finish(
                c.get("finishReason").and_then(Value::as_str),
                !calls.is_empty(),
            );
            (t, calls, f)
        }
        None if v.pointer("/promptFeedback/blockReason").is_some() => {
            (String::new(), vec![], "content_filter")
        }
        None => {
            return Err(UpstreamError::new(
                ErrorKind::Protocol,
                "gemini response has no candidates",
            ))
        }
    };
    let calls: Vec<Value> = calls
        .into_iter()
        .map(|mut c| {
            if let Some(o) = c.as_object_mut() {
                o.remove("index");
            }
            c
        })
        .collect();
    let mut msg = json!({"role":"assistant","content": if text.is_empty() && !calls.is_empty() { Value::Null } else { json!(text) }});
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
    }
    let id = v
        .get("responseId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    Ok(json!({
        "id": format!("chatcmpl-{id}"),
        "object": "chat.completion",
        "created": unix_now(),
        "model": v.get("modelVersion").and_then(Value::as_str).unwrap_or(model),
        "choices": [{"index":0,"message":msg,"finish_reason":finish}],
        "usage": usage_of(v).unwrap_or_default().to_value(),
    }))
}

pub struct StreamTranslator {
    id: String,
    model: String,
    created: u64,
    role_sent: bool,
    next_call: u64,
    saw_tool_calls: bool,
    usage: Option<Usage>,
}

impl StreamTranslator {
    pub fn new(model: &str) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            model: model.to_string(),
            created: unix_now(),
            role_sent: false,
            next_call: 0,
            saw_tool_calls: false,
            usage: None,
        }
    }

    pub fn handle(&mut self, v: &Value) -> Result<Vec<String>, UpstreamError> {
        let mut out = Vec::new();
        if let Some(e) = v.get("error") {
            let status = e.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            let msg = e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("gemini stream error");
            return Err(UpstreamError::status(status, msg));
        }
        if let Some(id) = v.get("responseId").and_then(Value::as_str) {
            self.id = format!("chatcmpl-{id}");
        }
        if let Some(u) = usage_of(v) {
            self.usage = Some(u);
        }
        let Some(cand) = v.get("candidates").and_then(|c| c.get(0)) else {
            if v.pointer("/promptFeedback/blockReason").is_some() {
                self.role_sent = true;
                out.push(chunk(
                    &self.id,
                    &self.model,
                    self.created,
                    json!({"role":"assistant","content":""}),
                    None,
                ));
                out.push(chunk(
                    &self.id,
                    &self.model,
                    self.created,
                    json!({}),
                    Some("content_filter"),
                ));
            }
            return Ok(out);
        };
        let parts = cand
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let (text, calls) = parts_to_message(&parts, &mut self.next_call);
        if !calls.is_empty() {
            self.saw_tool_calls = true;
        }
        let mut delta = Map::new();
        if !self.role_sent {
            delta.insert("role".into(), json!("assistant"));
            self.role_sent = true;
            if text.is_empty() {
                delta.insert("content".into(), json!(""));
            }
        }
        if !text.is_empty() {
            delta.insert("content".into(), json!(text));
        }
        if !calls.is_empty() {
            delta.insert("tool_calls".into(), Value::Array(calls));
        }
        if !delta.is_empty() {
            out.push(chunk(
                &self.id,
                &self.model,
                self.created,
                Value::Object(delta),
                None,
            ));
        }
        if let Some(r) = cand.get("finishReason").and_then(Value::as_str) {
            out.push(chunk(
                &self.id,
                &self.model,
                self.created,
                json!({}),
                Some(map_finish(Some(r), self.saw_tool_calls)),
            ));
        }
        Ok(out)
    }
}

impl Translator for StreamTranslator {
    fn push(&mut self, ev: &SseEvent) -> Result<Vec<String>, UpstreamError> {
        if ev.data.trim().is_empty() {
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(&ev.data).map_err(|e| {
            UpstreamError::new(ErrorKind::Protocol, format!("bad gemini event: {e}"))
        })?;
        self.handle(&v)
    }
    fn finish(&mut self) -> Vec<String> {
        match self.usage {
            Some(u) if self.role_sent => vec![usage_chunk(&self.id, &self.model, self.created, u)],
            _ => vec![],
        }
    }
}

#[async_trait]
impl Provider for Gemini {
    fn name(&self) -> &str {
        &self.c.name
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Gemini
    }

    async fn chat(&self, call: &Call<'_>) -> Result<UpstreamBody, UpstreamError> {
        let body = to_request(call.req)?;
        let path = if call.req.stream {
            format!("/models/{}:streamGenerateContent?alt=sse", call.model)
        } else {
            format!("/models/{}:generateContent", call.model)
        };
        let mut rb = self.c.post(&path, &call.headers).json(&body);
        if let Some(k) = &self.c.api_key {
            rb = rb.header("x-goog-api-key", k);
        }
        let resp = send(rb).await?;
        if call.req.stream {
            return Ok(UpstreamBody::Stream(translate_stream(
                resp,
                StreamTranslator::new(call.model),
            )));
        }
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        Ok(UpstreamBody::Complete(to_response(&v, call.model)?))
    }

    async fn embeddings(
        &self,
        model: &str,
        body: &Value,
        headers: HeaderMap,
    ) -> Result<Value, UpstreamError> {
        let inputs: Vec<String> = match body.get("input") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => return Err(bad("`input` must be a string or an array of strings")),
        };
        let reqs: Vec<Value> = inputs
            .iter()
            .map(|t| json!({"model": format!("models/{model}"), "content": {"parts": [{"text": t}]}}))
            .collect();
        let mut rb = self
            .c
            .post(&format!("/models/{model}:batchEmbedContents"), &headers)
            .json(&json!({"requests": reqs}));
        if let Some(k) = &self.c.api_key {
            rb = rb.header("x-goog-api-key", k);
        }
        let v: Value = send(rb).await?.json().await.map_err(map_reqwest)?;
        let data: Vec<Value> = v
            .get("embeddings")
            .and_then(Value::as_array)
            .map(|a| a.iter().enumerate().map(|(i, e)| json!({"object":"embedding","index":i,"embedding":e.get("values")})).collect())
            .unwrap_or_default();
        let toks: u64 = inputs.iter().map(|s| s.len() as u64 / 4 + 1).sum();
        Ok(
            json!({"object":"list","data":data,"model":model,"usage":{"prompt_tokens":toks,"total_tokens":toks}}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_stream(sse: &str) -> Vec<Value> {
        let mut p = SseParser::new();
        let mut t = StreamTranslator::new("gemini-2.0-flash");
        let mut out = Vec::new();
        for ev in p.push(sse.as_bytes()) {
            for s in t.push(&ev).unwrap() {
                out.push(serde_json::from_str::<Value>(&s).unwrap());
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
        let got = run_stream(include_str!("../../tests/fixtures/gemini/text.sse"));
        assert_eq!(
            got,
            expected(include_str!(
                "../../tests/fixtures/gemini/text.expected.jsonl"
            ))
        );
    }

    #[test]
    fn fixture_tool_stream() {
        let got = run_stream(include_str!("../../tests/fixtures/gemini/tool.sse"));
        assert_eq!(
            got,
            expected(include_str!(
                "../../tests/fixtures/gemini/tool.expected.jsonl"
            ))
        );
    }

    #[test]
    fn fixture_request_translation() {
        let req: ChatRequest =
            serde_json::from_str(include_str!("../../tests/fixtures/gemini/request.json")).unwrap();
        let want: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/gemini/request.upstream.json"
        ))
        .unwrap();
        assert_eq!(to_request(&req).unwrap(), want);
    }

    #[test]
    fn response_maps_finish_and_usage() {
        let v = json!({"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"MAX_TOKENS"}],
            "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7}});
        let r = to_response(&v, "g").unwrap();
        assert_eq!(r["choices"][0]["finish_reason"], "length");
        assert_eq!(r["choices"][0]["message"]["content"], "hi");
        assert_eq!(r["usage"]["total_tokens"], 7);
    }

    #[test]
    fn blocked_prompt_is_content_filter() {
        let r = to_response(&json!({"promptFeedback":{"blockReason":"SAFETY"}}), "g").unwrap();
        assert_eq!(r["choices"][0]["finish_reason"], "content_filter");
    }
}
