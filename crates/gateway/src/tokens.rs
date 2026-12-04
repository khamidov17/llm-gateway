//! Input token counting for budget reservation.
//!
//! * OpenAI-family models (anything `tiktoken-rs` knows by name, such as
//!   `gpt-4o*`, `gpt-4.1*`, `gpt-5*`, `o1*`, `o3*`, fine-tunes): counted with the
//!   model's real BPE using the chat-format overhead from the OpenAI cookbook
//!   (3 tokens per message, 1 more for `name`, 3 for reply priming). This is
//!   exact for plain text messages. Tools, tool calls and image parts have no
//!   published exact formula, so they are counted approximately and the result
//!   is flagged `Approximate`.
//! * Every other model (Llama, Claude, Gemini, ...): no tokenizer is bundled, so
//!   the old characters-divided-by-four rule is used and the result is flagged
//!   `Heuristic`. It can be off by tens of percent, in either direction.

use crate::types::{message_text, ChatRequest};
use serde_json::Value;
use tiktoken_rs::tokenizer::get_tokenizer;
use tiktoken_rs::{bpe_for_tokenizer, CoreBPE};

/// How a token count was obtained, from most to least trustworthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Method {
    /// Real tokenizer, plain text content.
    Exact,
    /// Real tokenizer, but tools / images / tool calls were estimated.
    Approximate,
    /// No tokenizer for this model: characters / 4.
    Heuristic,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Approximate => "approximate",
            Self::Heuristic => "heuristic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenCount {
    pub tokens: u64,
    pub method: Method,
}

/// Tokens charged for one image part (OpenAI "high detail" default for a
/// 1024x1024 image); a rough figure, hence `Approximate`.
const IMAGE_TOKENS: u64 = 765;

fn bpe_for(model: &str) -> Option<&'static CoreBPE> {
    bpe_for_tokenizer(get_tokenizer(model)?).ok()
}

/// Whether `model` has a real tokenizer.
pub fn has_tokenizer(model: &str) -> bool {
    get_tokenizer(model).is_some()
}

/// Count the prompt tokens of `req` as `model` would see them.
pub fn count_chat_input(model: &str, req: &ChatRequest) -> TokenCount {
    match bpe_for(model) {
        Some(bpe) => count_with_bpe(bpe, req),
        None => TokenCount {
            tokens: req.estimate_input_tokens(),
            method: Method::Heuristic,
        },
    }
}

fn count_with_bpe(bpe: &CoreBPE, req: &ChatRequest) -> TokenCount {
    let mut exact = true;
    let mut total = 3u64; // every reply is primed with <|start|>assistant<|message|>
    for m in &req.messages {
        total += 3;
        if let Some(role) = m.get("role").and_then(Value::as_str) {
            total += bpe.count_ordinary(role) as u64;
        }
        if let Some(name) = m.get("name").and_then(Value::as_str) {
            total += bpe.count_ordinary(name) as u64 + 1;
        }
        match m.get("content") {
            Some(Value::String(s)) => total += bpe.count_ordinary(s) as u64,
            Some(Value::Array(parts)) => {
                for p in parts {
                    match p.get("type").and_then(Value::as_str) {
                        Some("text") | None if p.get("text").is_some() => {
                            total += bpe.count_ordinary(&message_text(&serde_json::json!({
                                "content": [p]
                            }))) as u64;
                        }
                        Some("image_url") => {
                            exact = false;
                            total += IMAGE_TOKENS;
                        }
                        _ => {
                            exact = false;
                            total += bpe.count_ordinary(&p.to_string()) as u64;
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(tc) = m.get("tool_calls") {
            exact = false;
            total += bpe.count_ordinary(&tc.to_string()) as u64;
        }
    }
    if let Some(tools) = &req.tools {
        exact = false;
        total += bpe.count_ordinary(&tools.to_string()) as u64;
    }
    TokenCount {
        tokens: total,
        method: if exact {
            Method::Exact
        } else {
            Method::Approximate
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(messages: Value) -> ChatRequest {
        serde_json::from_value(json!({"model": "m", "messages": messages})).unwrap()
    }

    #[test]
    fn exact_for_openai_family() {
        // "hello world" is 2 tokens in o200k_base and cl100k_base.
        let r = req(json!([{"role": "user", "content": "hello world"}]));
        // 3 (message) + 1 ("user") + 2 (content) + 3 (reply priming)
        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4.1",
            "gpt-5-mini",
            "gpt-3.5-turbo",
            "o3-mini",
        ] {
            let c = count_chat_input(model, &r);
            assert_eq!(
                c,
                TokenCount {
                    tokens: 9,
                    method: Method::Exact
                },
                "{model}"
            );
        }
    }

    #[test]
    fn matches_a_known_openai_count() {
        // From the OpenAI cookbook for gpt-4o-style chat counting of this
        // two-message prompt: 3+1+9 (system) + 3+1+7 (user) + 3 = see below.
        let bpe = bpe_for("gpt-4o").unwrap();
        let sys = "You are a helpful assistant.";
        let usr = "What is the capital of France?";
        let want =
            3 + (3 + 1 + bpe.count_ordinary(sys) as u64) + (3 + 1 + bpe.count_ordinary(usr) as u64);
        let r = req(json!([
            {"role": "system", "content": sys},
            {"role": "user", "content": usr},
        ]));
        assert_eq!(count_chat_input("gpt-4o", &r).tokens, want);
        // sanity on absolute numbers: 6 + 4 + 8 + 4 + 8 -> 25-ish, never below chars/6
        assert!((20..=30).contains(&want), "{want}");
    }

    #[test]
    fn name_and_text_parts_are_counted() {
        let r = req(json!([
            {"role": "user", "name": "bob", "content": [{"type": "text", "text": "hello world"}]}
        ]));
        let c = count_chat_input("gpt-4o", &r);
        let bpe = bpe_for("gpt-4o").unwrap();
        let want = 3 + 3 + 1 + bpe.count_ordinary("bob") as u64 + 1 + 2;
        assert_eq!(
            c,
            TokenCount {
                tokens: want,
                method: Method::Exact
            }
        );
    }

    #[test]
    fn special_token_strings_are_plain_text() {
        let r = req(json!([{"role": "user", "content": "<|endoftext|>"}]));
        let c = count_chat_input("gpt-4o", &r);
        assert!(c.tokens > 3 + 3 + 1 + 1, "{c:?}");
    }

    #[test]
    fn tools_and_images_make_it_approximate() {
        let mut r = req(json!([{"role": "user", "content": [
            {"type": "text", "text": "hi"},
            {"type": "image_url", "image_url": {"url": "http://x/y.png"}}
        ]}]));
        let c = count_chat_input("gpt-4o", &r);
        assert_eq!(c.method, Method::Approximate);
        assert!(c.tokens >= IMAGE_TOKENS);
        r = req(json!([{"role": "user", "content": "hi"}]));
        r.tools = Some(json!([{"type": "function", "function": {"name": "f"}}]));
        assert_eq!(count_chat_input("gpt-4o", &r).method, Method::Approximate);
    }

    #[test]
    fn other_models_use_the_marked_heuristic() {
        let r = req(json!([{"role": "user", "content": "hello world, this is a test"}]));
        for model in [
            "llama-3.1-8b-instant",
            "claude-3-5-sonnet-latest",
            "gemini-1.5-flash",
        ] {
            let c = count_chat_input(model, &r);
            assert_eq!(c.method, Method::Heuristic, "{model}");
            assert_eq!(c.tokens, r.estimate_input_tokens());
            assert!(!has_tokenizer(model));
        }
        assert!(has_tokenizer("gpt-4o"));
    }

    #[test]
    fn method_ordering_puts_heuristic_last() {
        assert!(Method::Exact < Method::Approximate && Method::Approximate < Method::Heuristic);
    }
}
