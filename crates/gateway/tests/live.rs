//! Optional live smoke tests against real providers.
//!
//! Each test runs only when its API key is in the environment and otherwise
//! prints a skip notice and passes, so `cargo test` stays offline-safe. They
//! send a few tiny requests (max_tokens 16) and spend a negligible amount.
//!
//! | provider  | key                 | model override env      | default model            |
//! |-----------|---------------------|-------------------------|--------------------------|
//! | Groq      | `GROQ_API_KEY`      | `GROQ_LIVE_MODEL`       | `llama-3.1-8b-instant`   |
//! | OpenAI    | `OPENAI_API_KEY`    | `OPENAI_LIVE_MODEL`     | `gpt-4o-mini`            |
//! | Anthropic | `ANTHROPIC_API_KEY` | `ANTHROPIC_LIVE_MODEL`  | `claude-3-5-haiku-latest`|
//!
//! The scheduled workflow `.github/workflows/live.yml` runs them with repository
//! secrets when those are configured.

mod common;
use common::*;
use serde_json::{json, Value};

fn has(var: &str) -> bool {
    let ok = std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false);
    if !ok {
        eprintln!("{var} not set: skipping live test");
    }
    ok
}

fn model(var: &str, default: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

async fn smoke(kind: &str, base: &str, key_env: &str, upstream_model: &str) {
    let toml = format!(
        "[providers.live]\nkind = \"{kind}\"\nbase_url = \"{base}\"\napi_key = \"env:{key_env}\"\n\
         [models.live]\n[[models.live.targets]]\nprovider = \"live\"\nmodel = \"{upstream_model}\"\n"
    );
    let gw = gateway(&toml).await;
    let key = gw.create_key(json!({"name": "live"})).await;
    let body = json!({
        "model": "live",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "Reply with the single word: pong"}]
    });

    // non-streaming
    let r = gw.chat(&key, body.clone()).await;
    assert_eq!(r.status(), 200, "{kind} non-stream");
    assert_eq!(r.headers()["x-gateway-provider"], "live");
    let v: Value = r.json().await.unwrap();
    let text = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
    assert!(!text.trim().is_empty(), "{kind}: empty completion: {v}");
    assert!(
        v["usage"]["prompt_tokens"].as_u64().unwrap_or(0) > 0,
        "{kind}: no usage in {v}"
    );

    // streaming: chunks arrive and the stream ends with [DONE]
    let mut s = body;
    s["stream"] = json!(true);
    let r = gw.chat(&key, s).await;
    assert_eq!(r.status(), 200, "{kind} stream");
    let payloads = sse_payloads(r).await;
    assert_eq!(
        payloads.last().map(String::as_str),
        Some("[DONE]"),
        "{kind}"
    );
    let streamed: String = payloads
        .iter()
        .filter_map(|p| serde_json::from_str::<Value>(p).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert!(!streamed.trim().is_empty(), "{kind}: streamed no text");
}

#[tokio::test]
async fn live_groq() {
    if has("GROQ_API_KEY") {
        smoke(
            "openai",
            "https://api.groq.com/openai/v1",
            "GROQ_API_KEY",
            &model("GROQ_LIVE_MODEL", "llama-3.1-8b-instant"),
        )
        .await;
    }
}

#[tokio::test]
async fn live_openai() {
    if has("OPENAI_API_KEY") {
        smoke(
            "openai",
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
            &model("OPENAI_LIVE_MODEL", "gpt-4o-mini"),
        )
        .await;
    }
}

#[tokio::test]
async fn live_anthropic() {
    if has("ANTHROPIC_API_KEY") {
        smoke(
            "anthropic",
            "https://api.anthropic.com/v1",
            "ANTHROPIC_API_KEY",
            &model("ANTHROPIC_LIVE_MODEL", "claude-3-5-haiku-latest"),
        )
        .await;
    }
}
