//! LLM gateway library: an OpenAI-compatible proxy with routing, failover,
//! rate limits, budgets, caching, guardrails and observability.

pub mod admin;
pub mod api;
pub mod auth;
pub mod breaker;
pub mod budget;
pub mod cache;
pub mod config;
pub mod cost;
pub mod error;
pub mod exec;
pub mod guardrails;
pub mod keys;
pub mod observability;
pub mod pipeline;
pub mod providers;
pub mod ratelimit;
pub mod router;
pub mod server;
pub mod sse;
pub mod state;
pub mod store;
pub mod timeutil;
pub mod tokens;
pub mod types;
