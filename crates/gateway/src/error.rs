//! Gateway error type, mapped to OpenAI-style error bodies.

use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("{0}")]
    BadRequest(String),
    #[error("invalid or missing API key")]
    Unauthorized,
    #[error("{0}")]
    Forbidden(String),
    #[error("model `{0}` not found")]
    ModelNotFound(String),
    #[error("{0}")]
    NotFound(String),
    #[error("rate limit exceeded: {kind}")]
    RateLimited {
        kind: &'static str,
        retry_after: Duration,
    },
    #[error("monthly budget exhausted")]
    BudgetExceeded,
    #[error("request body too large")]
    PayloadTooLarge,
    #[error("request blocked by guardrail: {0}")]
    Blocked(String),
    #[error("{0}")]
    NotImplemented(String),
    #[error("upstream error: {message}")]
    Upstream {
        status: u16,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("no upstream target available")]
    NoTargetAvailable,
    #[error("upstream timed out")]
    Timeout,
    #[error("internal error: {0}")]
    Internal(String),
}

impl GatewayError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::ModelNotFound(_) | Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::BudgetExceeded => StatusCode::PAYMENT_REQUIRED,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Blocked(_) => StatusCode::BAD_REQUEST,
            Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
            Self::Upstream { status, .. } => match *status {
                429 => StatusCode::TOO_MANY_REQUESTS,
                400 | 404 | 413 | 422 => {
                    StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
                }
                _ => StatusCode::BAD_GATEWAY,
            },
            Self::NoTargetAvailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// OpenAI-style `type` field.
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::BadRequest(_) | Self::Blocked(_) | Self::PayloadTooLarge => {
                "invalid_request_error"
            }
            Self::ModelNotFound(_) => "model_not_found",
            Self::NotFound(_) => "not_found",
            Self::Unauthorized => "authentication_error",
            Self::Forbidden(_) => "permission_error",
            Self::RateLimited { .. } => "rate_limit_exceeded",
            Self::BudgetExceeded => "budget_exceeded",
            Self::NotImplemented(_) => "not_implemented",
            Self::Upstream { .. } => "upstream_error",
            Self::NoTargetAvailable => "no_available_target",
            Self::Timeout => "upstream_timeout",
            Self::Internal(_) => "internal_error",
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Unauthorized => "invalid_api_key",
            Self::ModelNotFound(_) => "model_not_found",
            Self::NotFound(_) => "not_found",
            Self::RateLimited { kind, .. } => {
                if *kind == "tokens" {
                    "tokens_per_minute_exceeded"
                } else {
                    "requests_per_minute_exceeded"
                }
            }
            Self::BudgetExceeded => "insufficient_budget",
            Self::Blocked(_) => "guardrail_blocked",
            Self::PayloadTooLarge => "request_too_large",
            _ => self.error_type(),
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => Some(*retry_after),
            Self::Upstream { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub fn body(&self) -> serde_json::Value {
        json!({"error": {
            "message": self.to_string(),
            "type": self.error_type(),
            "code": self.code(),
            "param": null,
        }})
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let mut resp = (self.status(), axum::Json(self.body())).into_response();
        if let Some(ra) = self.retry_after() {
            let secs = ra.as_secs_f64().ceil().max(1.0) as u64;
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, v);
            }
        }
        resp
    }
}

impl From<sqlx::Error> for GatewayError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "database error");
        Self::Internal("database error".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_402_and_rate_limit_has_retry_after() {
        assert_eq!(
            GatewayError::BudgetExceeded.status(),
            StatusCode::PAYMENT_REQUIRED
        );
        let r = GatewayError::RateLimited {
            kind: "requests",
            retry_after: Duration::from_millis(1500),
        }
        .into_response();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("2")
        );
    }

    #[test]
    fn body_is_openai_shaped() {
        let b = GatewayError::ModelNotFound("x".into()).body();
        assert_eq!(b["error"]["type"], "model_not_found");
        assert!(b["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains('x')));
    }
}
