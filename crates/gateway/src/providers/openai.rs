//! OpenAI and OpenAI-compatible upstreams (Groq, Together, vLLM, Ollama, mock).

use super::*;
use crate::types::Usage;

pub struct OpenAi {
    pub(crate) c: Common,
}

struct Passthrough {
    done: bool,
}

impl Translator for Passthrough {
    fn push(&mut self, ev: &SseEvent) -> Result<Vec<String>, UpstreamError> {
        let d = ev.data.trim();
        if d == "[DONE]" {
            self.done = true;
            return Ok(vec![]);
        }
        if d.is_empty() {
            return Ok(vec![]);
        }
        // Mid-stream error objects (some providers send them as data frames).
        if d.starts_with("{\"error\"") {
            let msg = serde_json::from_str::<Value>(d)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "upstream stream error".into());
            return Err(UpstreamError::new(ErrorKind::Protocol, msg));
        }
        Ok(vec![d.to_string()])
    }
    fn finish(&mut self) -> Vec<String> {
        vec![]
    }
    fn is_done(&self) -> bool {
        self.done
    }
}

pub(crate) fn request_body(call: &Call<'_>) -> Result<Value, UpstreamError> {
    let mut body = serde_json::to_value(call.req)
        .map_err(|e| UpstreamError::status(400, format!("invalid request: {e}")))?;
    if let Some(o) = body.as_object_mut() {
        o.insert("model".into(), Value::String(call.model.to_string()));
        if call.req.stream {
            // Ask for a final usage chunk so cost accounting is exact.
            let so = o
                .entry("stream_options")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(so) = so.as_object_mut() {
                so.entry("include_usage").or_insert(Value::Bool(true));
            }
        }
    }
    Ok(body)
}

#[async_trait]
impl Provider for OpenAi {
    fn name(&self) -> &str {
        &self.c.name
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Openai
    }

    async fn chat(&self, call: &Call<'_>) -> Result<UpstreamBody, UpstreamError> {
        let body = request_body(call)?;
        let mut rb = self.c.post("/chat/completions", &call.headers).json(&body);
        if let Some(k) = &self.c.api_key {
            rb = rb.bearer_auth(k);
        }
        let resp = send(rb).await?;
        if call.req.stream {
            return Ok(UpstreamBody::Stream(translate_stream(
                resp,
                Passthrough { done: false },
            )));
        }
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        if Usage::from_value(&v).is_none() {
            tracing::debug!(provider = %self.c.name, "upstream response had no usage");
        }
        Ok(UpstreamBody::Complete(v))
    }

    async fn embeddings(
        &self,
        model: &str,
        body: &Value,
        headers: HeaderMap,
    ) -> Result<Value, UpstreamError> {
        let mut b = body.clone();
        if let Some(o) = b.as_object_mut() {
            o.insert("model".into(), Value::String(model.to_string()));
        }
        let mut rb = self.c.post("/embeddings", &headers).json(&b);
        if let Some(k) = &self.c.api_key {
            rb = rb.bearer_auth(k);
        }
        send(rb).await?.json().await.map_err(map_reqwest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(stream: bool) -> ChatRequest {
        serde_json::from_value(
            serde_json::json!({"model":"alias","messages":[],"stream":stream,"seed":1}),
        )
        .unwrap()
    }

    #[test]
    fn body_swaps_model_and_requests_usage() {
        let r = req(true);
        let b = request_body(&Call {
            model: "gpt-x",
            req: &r,
            headers: HeaderMap::new(),
        })
        .unwrap();
        assert_eq!(b["model"], "gpt-x");
        assert_eq!(b["stream_options"]["include_usage"], true);
        assert_eq!(b["seed"], 1);
        let r = req(false);
        let b = request_body(&Call {
            model: "gpt-x",
            req: &r,
            headers: HeaderMap::new(),
        })
        .unwrap();
        assert!(b.get("stream_options").is_none());
    }

    #[test]
    fn passthrough_stops_at_done() {
        let mut t = Passthrough { done: false };
        let out = t
            .push(&SseEvent {
                event: None,
                data: "{\"a\":1}".into(),
            })
            .unwrap();
        assert_eq!(out, vec!["{\"a\":1}".to_string()]);
        assert!(!t.is_done());
        t.push(&SseEvent {
            event: None,
            data: "[DONE]".into(),
        })
        .unwrap();
        assert!(t.is_done());
        assert!(t
            .push(&SseEvent {
                event: None,
                data: "{\"error\":{\"message\":\"x\"}}".into()
            })
            .is_err());
    }
}
