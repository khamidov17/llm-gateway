//! OpenAI-compatible wire types. Messages are kept as raw JSON so that every
//! provider-specific field survives the round trip.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ChatRequest {
    /// Output token cap requested by the client, if any.
    pub fn output_cap(&self) -> Option<u64> {
        self.max_completion_tokens.or(self.max_tokens)
    }

    /// Clamp the output cap to `limit` (sets it when the client sent none).
    pub fn clamp_output(&mut self, limit: u64) {
        match self.output_cap() {
            Some(c) if c <= limit => {}
            _ => {
                self.max_tokens = Some(limit);
                self.max_completion_tokens = None;
            }
        }
    }

    /// Rough input token estimate (about four characters per token).
    pub fn estimate_input_tokens(&self) -> u64 {
        let chars: usize = self.messages.iter().map(value_text_len).sum();
        (chars as u64 / 4).max(1) + 4 * self.messages.len() as u64
    }

    /// Plain text of the last user message, if any.
    pub fn last_user_text(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .map(message_text)
    }

    /// Plain text of all system messages joined.
    pub fn system_text(&self) -> String {
        self.messages
            .iter()
            .filter(|m| {
                matches!(
                    m.get("role").and_then(Value::as_str),
                    Some("system" | "developer")
                )
            })
            .map(message_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn value_text_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(a) => a.iter().map(value_text_len).sum(),
        Value::Object(o) => o.iter().map(|(_, v)| value_text_len(v)).sum(),
        _ => 0,
    }
}

/// Text content of a chat message (string content or concatenated text parts).
pub fn message_text(m: &Value) -> String {
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

impl Usage {
    pub fn new(prompt: u64, completion: u64) -> Self {
        Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
        }
    }

    /// Extract from an OpenAI-style `usage` object.
    pub fn from_value(v: &Value) -> Option<Self> {
        let u = v.get("usage").filter(|u| u.is_object())?;
        let p = u.get("prompt_tokens").and_then(Value::as_u64)?;
        let c = u
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Some(Self::new(p, c))
    }

    pub fn to_value(self) -> Value {
        serde_json::json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddingsRequest {
    pub model: String,
    pub input: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Unix seconds now.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip_keeps_unknown_fields() {
        let v = json!({"model":"m","messages":[{"role":"user","content":"hi"}],"seed":7,"logprobs":true});
        let r: ChatRequest = serde_json::from_value(v).unwrap();
        let back = serde_json::to_value(&r).unwrap();
        assert_eq!(back["seed"], 7);
        assert_eq!(back["logprobs"], true);
        assert_eq!(r.last_user_text().as_deref(), Some("hi"));
    }

    #[test]
    fn clamp_output_sets_and_lowers() {
        let mut r: ChatRequest =
            serde_json::from_value(json!({"model":"m","messages":[],"max_tokens":9000})).unwrap();
        r.clamp_output(100);
        assert_eq!(r.output_cap(), Some(100));
        let mut r2: ChatRequest =
            serde_json::from_value(json!({"model":"m","messages":[]})).unwrap();
        r2.clamp_output(50);
        assert_eq!(r2.output_cap(), Some(50));
    }
}
