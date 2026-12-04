//! LLM gateway library: an OpenAI-compatible proxy with routing, failover,
//! rate limits, budgets, caching, guardrails and observability.

pub mod auth;
pub mod breaker;
pub mod budget;
pub mod cache;
pub mod config;
pub mod cost;
pub mod error;
pub mod guardrails;
pub mod keys;
pub mod observability;
pub mod pipeline;
pub mod providers;
pub mod ratelimit;
pub mod sse;
pub mod store;
pub mod types;
pub mod exec;
pub mod router;
pub mod state;
pub mod api;
pub mod admin;
pub mod server;
