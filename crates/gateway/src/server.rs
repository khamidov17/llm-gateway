//! HTTP router assembly.

use crate::state::AppState;
use crate::{admin, api};
use axum::routing::{delete, get, post};
use axum::Router;
use std::sync::Arc;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

pub fn router(st: Arc<AppState>) -> Router {
    let dashboard =
        ServeDir::new(&st.cfg.server.dashboard_dir).append_index_html_on_directories(true);
    Router::new()
        .route("/v1/chat/completions", post(api::chat_completions))
        .route("/v1/embeddings", post(api::embeddings))
        .route("/v1/models", get(api::models))
        .route("/healthz", get(api::healthz))
        .route("/metrics", get(api::metrics))
        .route("/admin/keys", post(admin::create_key).get(admin::list_keys))
        .route("/admin/keys/:id", delete(admin::delete_key))
        .route("/admin/usage", get(admin::usage))
        .route("/admin/requests", get(admin::requests))
        .route("/admin/health/providers", get(admin::provider_health))
        .nest_service("/dashboard", dashboard)
        .fallback(api::not_found)
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|_: &axum::http::Request<_>| tracing::debug_span!("http")),
        )
        .with_state(st)
}

/// Serve until `shutdown` resolves.
pub async fn serve(
    st: Arc<AppState>,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(st))
        .with_graceful_shutdown(shutdown)
        .await
}
