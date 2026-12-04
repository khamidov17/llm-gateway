#![allow(dead_code)]
//! Test harness: spawns mock upstreams and a gateway on random ports.

use llm_gateway::config::Config;
use llm_gateway::pipeline::Pipeline;
use llm_gateway::state::AppState;
use mock_upstream::{MockConfig, Shared};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

pub const ADMIN: &str = "test-admin";

pub struct Gateway {
    pub base: String,
    pub state: Arc<AppState>,
    pub http: reqwest::Client,
}

pub async fn mock(cfg: MockConfig) -> (String, Shared) {
    let (addr, m) = mock_upstream::spawn(cfg, "127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .await
        .unwrap();
    (format!("http://{addr}/v1"), m)
}

/// `toml_body` holds providers/models/etc; server and routing defaults are prepended
/// unless the caller already defines the sections.
pub async fn gateway(toml_body: &str) -> Gateway {
    gateway_with(toml_body, Pipeline::noop()).await
}

pub async fn gateway_with(toml_body: &str, pipeline: Pipeline) -> Gateway {
    gateway_opts(
        "pricing_file = \"/nonexistent/pricing.toml\"",
        toml_body,
        pipeline,
    )
    .await
}

/// `server_extra` lines are added to the `[server]` section.
pub async fn gateway_opts(server_extra: &str, toml_body: &str, pipeline: Pipeline) -> Gateway {
    let text = format!(
        "[server]\nadmin_token = \"{ADMIN}\"\ndatabase_url = \"sqlite::memory:\"\n{server_extra}\n\n{toml_body}"
    );
    let cfg = Config::parse(&text).expect("test config");
    let st = AppState::build_with(cfg, pipeline, None)
        .await
        .expect("state");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st2 = st.clone();
    tokio::spawn(async move {
        let _ = llm_gateway::server::serve(st2, listener, std::future::pending()).await;
    });
    Gateway {
        base: format!("http://{addr}"),
        state: st,
        http: reqwest::Client::new(),
    }
}

impl Gateway {
    pub async fn create_key(&self, body: Value) -> String {
        let r = self
            .http
            .post(format!("{}/admin/keys", self.base))
            .bearer_auth(ADMIN)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201, "create key failed");
        r.json::<Value>().await.unwrap()["key"]
            .as_str()
            .unwrap()
            .to_string()
    }

    pub async fn chat(&self, key: &str, body: Value) -> reqwest::Response {
        self.http
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(key)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    pub async fn admin_get(&self, path: &str) -> Value {
        self.http
            .get(format!("{}{path}", self.base))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

pub fn msg(text: &str) -> Value {
    json!({"model": "fast", "messages": [{"role": "user", "content": text}]})
}

pub fn provider_toml(name: &str, base: &str) -> String {
    format!("[providers.{name}]\nkind = \"openai\"\nbase_url = \"{base}\"\n")
}

/// Wait until `f` returns true (polling), up to ~3 seconds.
pub async fn eventually<F: FnMut() -> Fut, Fut: std::future::Future<Output = bool>>(
    mut f: F,
) -> bool {
    for _ in 0..60 {
        if f().await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Collect an SSE body into its `data:` payloads.
pub async fn sse_payloads(r: reqwest::Response) -> Vec<String> {
    let text = r.text().await.unwrap();
    text.split("\n\n")
        .filter_map(|e| e.trim().strip_prefix("data: ").map(str::to_string))
        .collect()
}

/// Single-alias config with the given (provider name, base url) targets in priority order.
pub fn alias_toml(targets: &[(&str, &str)], routing: &str) -> String {
    let mut s = String::from(routing);
    s.push('\n');
    for (n, b) in targets {
        s.push_str(&provider_toml(n, b));
    }
    s.push_str("[models.fast]\n");
    for (i, (n, _)) in targets.iter().enumerate() {
        s.push_str(&format!(
            "[[models.fast.targets]]\nprovider = \"{n}\"\nmodel = \"mock-model\"\npriority = {}\n",
            i + 1
        ));
    }
    s
}
