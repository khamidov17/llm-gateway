use clap::Parser;
use llm_gateway::config::Config;
use llm_gateway::state::AppState;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "llm-gateway", version, about = "OpenAI-compatible LLM gateway")]
struct Args {
    /// Path to the TOML config file.
    #[arg(
        short,
        long,
        env = "GATEWAY_CONFIG",
        default_value = "config/gateway.toml"
    )]
    config: PathBuf,
    /// Override the listen address.
    #[arg(long, env = "GATEWAY_LISTEN")]
    listen: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let mut cfg = Config::load(&args.config)?;
    if let Some(l) = args.listen {
        cfg.server.listen = l;
    }
    let listen = cfg.server.listen.clone();
    let st = AppState::build(cfg).await?;
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!(addr = %listener.local_addr()?, "llm-gateway listening");
    // Pick up key changes made by other instances.
    let keys = st.keys.clone();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            t.tick().await;
            if let Err(e) = keys.refresh().await {
                tracing::warn!(error = %e, "key refresh failed");
            }
        }
    });
    llm_gateway::server::serve(st, listener, async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutting down");
    })
    .await?;
    Ok(())
}
