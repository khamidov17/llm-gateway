//! End-to-end checks for the translating providers against canned upstreams.

mod common;
use axum::http::{header, HeaderMap};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use common::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    format!("http://{addr}")
}

fn sse(body: &'static str) -> axum::response::Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn toml(kind: &str, base: &str, model: &str) -> String {
    format!(
        "[providers.p]\nkind = \"{kind}\"\nbase_url = \"{base}\"\napi_key = \"secret-upstream\"\n[models.fast]\n[[models.fast.targets]]\nprovider = \"p\"\nmodel = \"{model}\"\n"
    )
}

#[tokio::test]
async fn anthropic_non_stream_and_stream() {
    let seen: Arc<Mutex<Vec<(Value, String, String)>>> = Arc::default();
    let s2 = seen.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |h: HeaderMap, Json(b): Json<Value>| {
            let s = s2.clone();
            async move {
                let key = h.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let ver = h.get("anthropic-version").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let stream = b["stream"] == true;
                s.lock().unwrap().push((b, key, ver));
                if stream {
                    sse(include_str!("fixtures/anthropic/text.sse"))
                } else {
                    Json(json!({"id":"msg_1","model":"claude-x","stop_reason":"end_turn",
                        "content":[{"type":"text","text":"Hi there"}],"usage":{"input_tokens":11,"output_tokens":4}}))
                    .into_response()
                }
            }
        }),
    );
    let base = serve(app).await;
    let gw = gateway(&toml("anthropic", &format!("{base}/v1"), "claude-x")).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let body = json!({"model":"fast","messages":[{"role":"system","content":"be nice"},{"role":"user","content":"hi"}],"max_tokens":50});
    let v: Value = gw.chat(&key, body.clone()).await.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Hi there");
    assert_eq!(v["usage"]["total_tokens"], 15);
    {
        let g = seen.lock().unwrap();
        assert_eq!(g[0].0["system"], "be nice");
        assert_eq!(g[0].0["max_tokens"], 50);
        assert_eq!(g[0].1, "secret-upstream");
        assert_eq!(g[0].2, "2023-06-01");
    }
    let mut sb = body;
    sb["stream"] = json!(true);
    sb["stream_options"] = json!({"include_usage": true});
    let r = gw.chat(&key, sb).await;
    assert_eq!(r.status(), 200);
    let p = sse_payloads(r).await;
    assert_eq!(p.last().map(String::as_str), Some("[DONE]"));
    let text: String = p
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_string)
        })
        .collect();
    assert_eq!(text, "Hello world");
    let usage = p
        .iter()
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .find(|v| v.get("usage").is_some())
        .unwrap();
    assert_eq!(usage["usage"]["prompt_tokens"], 25);
}

#[tokio::test]
async fn gemini_non_stream_and_stream() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s1 = seen.clone();
    let app = Router::new().route(
        "/v1beta/models/:action",
        post(move |axum::extract::Path(action): axum::extract::Path<String>, h: HeaderMap| {
            let s = s1.clone();
            async move {
                s.lock().unwrap().push(h.get("x-goog-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string());
                if action == "gem:streamGenerateContent" {
                    sse(include_str!("fixtures/gemini/text.sse"))
                } else {
                    Json(json!({"candidates":[{"content":{"parts":[{"text":"Ciao"}]},"finishReason":"STOP"}],
                        "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}}))
                    .into_response()
                }
            }
        }),
    );
    let base = serve(app).await;
    let gw = gateway(&toml("gemini", &format!("{base}/v1beta"), "gem")).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let body = json!({"model":"fast","messages":[{"role":"user","content":"hi"}]});
    let v: Value = gw.chat(&key, body.clone()).await.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Ciao");
    let mut sb = body;
    sb["stream"] = json!(true);
    let p = sse_payloads(gw.chat(&key, sb).await).await;
    assert_eq!(p.last().map(String::as_str), Some("[DONE]"));
    assert!(p.iter().any(|d| d.contains("Hel")));
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["secret-upstream", "secret-upstream"]
    );
}

#[tokio::test]
async fn no_failover_after_first_byte_error_event_is_emitted() {
    // Upstream sends one chunk, then a broken frame: the client must see an error event and no [DONE].
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse("data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"error\":{\"message\":\"boom\"}}\n\n")
        }),
    );
    let base = serve(app).await;
    let (b, mb) = mock(mock_upstream::MockConfig::default()).await;
    let t = format!(
        "[routing]\nmax_attempts_per_target = 1\n{}{}[models.fast]\n[[models.fast.targets]]\nprovider = \"p\"\nmodel = \"m\"\npriority = 1\n[[models.fast.targets]]\nprovider = \"b\"\nmodel = \"m\"\npriority = 2\n",
        provider_toml("p", &format!("{base}/v1")),
        provider_toml("b", &b)
    );
    let gw = gateway(&t).await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let mut body = msg("x");
    body["stream"] = json!(true);
    let p = sse_payloads(gw.chat(&key, body).await).await;
    assert!(p.iter().any(|d| d.contains("stream_interrupted")));
    assert!(!p.iter().any(|d| d == "[DONE]"));
    assert_eq!(
        mb.chat_requests(),
        0,
        "must not fail over once bytes were sent"
    );
    assert!(
        eventually(|| async {
            let v = gw.admin_get("/admin/requests?limit=1").await;
            v["rows"][0]["status"] == 502
        })
        .await
    );
}
