use clap::Parser;
use mock_upstream::MockConfig;
use std::net::SocketAddr;

#[derive(Parser)]
#[command(
    name = "mock-upstream",
    about = "OpenAI-format mock upstream for tests and benchmarks"
)]
struct Args {
    #[arg(long, env = "MOCK_LISTEN", default_value = "127.0.0.1:9000")]
    listen: SocketAddr,
    #[arg(long, env = "MOCK_LATENCY_MS", default_value_t = 0)]
    latency_ms: u64,
    #[arg(long, env = "MOCK_TOKENS_PER_SEC", default_value_t = 0)]
    tokens_per_sec: u64,
    #[arg(long, env = "MOCK_STREAM_TOKENS", default_value_t = 50)]
    stream_tokens: u64,
    #[arg(long, env = "MOCK_ERROR_RATE", default_value_t = 0.0)]
    error_rate: f64,
    #[arg(long, env = "MOCK_RATE_LIMIT_RATE", default_value_t = 0.0)]
    rate_limit_rate: f64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let a = Args::parse();
    let cfg = MockConfig {
        latency_ms: a.latency_ms,
        tokens_per_sec: a.tokens_per_sec,
        stream_tokens: a.stream_tokens,
        error_rate: a.error_rate,
        rate_limit_rate: a.rate_limit_rate,
        ..MockConfig::default()
    };
    let (addr, _m) = mock_upstream::spawn(cfg, a.listen).await?;
    tracing::info!(%addr, "mock-upstream listening");
    std::future::pending::<()>().await;
    Ok(())
}
