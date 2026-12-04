CREATE TABLE IF NOT EXISTS api_keys (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    team TEXT,
    key_hash TEXT NOT NULL UNIQUE,
    key_prefix TEXT NOT NULL,
    allowed_models TEXT NOT NULL DEFAULT '[]',
    rpm INTEGER,
    tpm INTEGER,
    monthly_budget_usd REAL,
    max_tokens INTEGER,
    semantic_cache INTEGER NOT NULL DEFAULT 0,
    redact_upstream INTEGER NOT NULL DEFAULT 0,
    injection_mode TEXT NOT NULL DEFAULT 'off',
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
);

-- One row per request: usage ledger and request log in a single table.
CREATE TABLE IF NOT EXISTS requests (
    id TEXT PRIMARY KEY,
    ts INTEGER NOT NULL,
    key_id TEXT NOT NULL,
    key_name TEXT NOT NULL,
    model TEXT NOT NULL,
    provider TEXT NOT NULL DEFAULT '',
    upstream_model TEXT NOT NULL DEFAULT '',
    status INTEGER NOT NULL,
    stream INTEGER NOT NULL DEFAULT 0,
    latency_ms INTEGER NOT NULL DEFAULT 0,
    ttft_ms INTEGER,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL NOT NULL DEFAULT 0,
    cache TEXT NOT NULL DEFAULT 'miss',
    error_type TEXT,
    flags TEXT NOT NULL DEFAULT '',
    prompt_preview TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests (ts);
CREATE INDEX IF NOT EXISTS idx_requests_key_ts ON requests (key_id, ts);
