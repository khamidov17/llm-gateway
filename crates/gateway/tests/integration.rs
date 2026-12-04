mod common;
use common::*;
use mock_upstream::MockConfig;
use serde_json::{json, Value};

#[tokio::test]
async fn chat_roundtrip_and_headers() {
    let (base, _m) = mock(MockConfig { stream_tokens: 5, ..Default::default() }).await;
    let gw = gateway(&format!(
        "{}\n[models.fast]\n[[models.fast.targets]]\nprovider = \"m\"\nmodel = \"mock-model\"\n",
        provider_toml("m", &base)
    ))
    .await;
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, msg("hello")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-gateway-provider"], "m");
    assert_eq!(r.headers()["x-gateway-cache"], "miss");
    assert!(r.headers().contains_key("x-gateway-request-id"));
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "tok0 tok1 tok2 tok3 tok4");
}

#[tokio::test]
async fn rejects_bad_key_and_unknown_model() {
    let (base, _m) = mock(MockConfig::default()).await;
    let gw = gateway(&format!(
        "{}\n[models.fast]\n[[models.fast.targets]]\nprovider = \"m\"\nmodel = \"x\"\n",
        provider_toml("m", &base)
    ))
    .await;
    let r = gw.chat("sk-nope", msg("x")).await;
    assert_eq!(r.status(), 401);
    assert_eq!(r.json::<Value>().await.unwrap()["error"]["type"], "authentication_error");
    let key = gw.create_key(json!({"name": "t"})).await;
    let r = gw.chat(&key, json!({"model":"nope","messages":[{"role":"user","content":"x"}]})).await;
    assert_eq!(r.status(), 404);
}
