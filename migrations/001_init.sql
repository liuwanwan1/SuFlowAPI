-- SuFlow API: Initial schema
-- Run: psql -U suflow -d suflow_api -f migrations/001_init.sql
-- Or: sqlx migrate run (with DATABASE_URL set)

-- ============================================================
-- Provider Keys (real API keys from LLM providers)
-- ============================================================
CREATE TABLE IF NOT EXISTS provider_keys (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    provider    VARCHAR(64)  NOT NULL,
    key         TEXT         NOT NULL,
    base_url    TEXT,
    label       VARCHAR(255) NOT NULL,
    enabled     BOOLEAN      NOT NULL DEFAULT true,
    rpm_limit   INTEGER      NOT NULL DEFAULT 60,
    tpm_limit   INTEGER      NOT NULL DEFAULT 100000,
    created_at  TIMESTAMPTZ  NOT NULL DEFAULT now()
);

CREATE INDEX idx_provider_keys_provider ON provider_keys(provider);
CREATE INDEX idx_provider_keys_enabled  ON provider_keys(enabled);

-- ============================================================
-- User Keys (generated keys distributed to end users)
-- ============================================================
CREATE TABLE IF NOT EXISTS user_keys (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    key                 VARCHAR(128) NOT NULL UNIQUE,
    label               VARCHAR(255) NOT NULL,
    enabled             BOOLEAN      NOT NULL DEFAULT true,
    allowed_providers   TEXT[]       NOT NULL DEFAULT '{}',
    daily_token_limit   BIGINT       NOT NULL DEFAULT 1000000,
    monthly_token_limit BIGINT       NOT NULL DEFAULT 10000000,
    created_at          TIMESTAMPTZ  NOT NULL DEFAULT now()
);

CREATE INDEX idx_user_keys_key     ON user_keys(key);
CREATE INDEX idx_user_keys_enabled ON user_keys(enabled);

-- ============================================================
-- Usage Records (one row per API request)
-- Partitioned by day for query performance on large datasets
-- ============================================================
CREATE TABLE IF NOT EXISTS usage_records (
    id           BIGSERIAL,
    timestamp    TIMESTAMPTZ NOT NULL DEFAULT now(),
    key_id       VARCHAR(64) NOT NULL,
    is_user_key  BOOLEAN     NOT NULL,
    key_label    VARCHAR(255),
    provider     VARCHAR(64),
    model        VARCHAR(128),
    tokens       INTEGER     NOT NULL DEFAULT 0,
    latency_ms   BIGINT      NOT NULL DEFAULT 0,
    is_error     BOOLEAN     NOT NULL DEFAULT false,
    error_msg    TEXT
) PARTITION BY RANGE (timestamp);

-- Create partitions for current and next month
-- (In production, automate with pg_partman or cron)
CREATE TABLE IF NOT EXISTS usage_records_2025_06 PARTITION OF usage_records
    FOR VALUES FROM ('2025-06-01') TO ('2025-07-01');
CREATE TABLE IF NOT EXISTS usage_records_2025_07 PARTITION OF usage_records
    FOR VALUES FROM ('2025-07-01') TO ('2025-08-01');
CREATE TABLE IF NOT EXISTS usage_records_2025_08 PARTITION OF usage_records
    FOR VALUES FROM ('2025-08-01') TO ('2025-09-01');

CREATE INDEX idx_usage_key_id    ON usage_records(key_id);
CREATE INDEX idx_usage_timestamp ON usage_records(timestamp DESC);
CREATE INDEX idx_usage_provider  ON usage_records(provider);
CREATE INDEX idx_usage_is_error  ON usage_records(is_error) WHERE is_error = true;

-- ============================================================
-- Anomaly Alerts (deduplicated by key_id + rule)
-- ============================================================
CREATE TABLE IF NOT EXISTS anomaly_alerts (
    id           BIGSERIAL PRIMARY KEY,
    key_id       VARCHAR(64)  NOT NULL,
    rule         VARCHAR(32)  NOT NULL,
    severity     VARCHAR(16)  NOT NULL DEFAULT 'warning',
    message      TEXT         NOT NULL,
    detected_at  TIMESTAMPTZ  NOT NULL DEFAULT now(),
    acknowledged BOOLEAN      NOT NULL DEFAULT false
);

CREATE INDEX idx_alerts_active ON anomaly_alerts(key_id) WHERE acknowledged = false;
CREATE INDEX idx_alerts_time   ON anomaly_alerts(detected_at DESC);

-- Unique constraint: one active alert per key per rule
CREATE UNIQUE INDEX idx_alerts_dedup ON anomaly_alerts(key_id, rule) WHERE acknowledged = false;

-- ============================================================
-- Key Usage Stats (materialized hourly aggregation)
-- ============================================================
CREATE TABLE IF NOT EXISTS key_usage_hourly (
    key_id       VARCHAR(64)  NOT NULL,
    hour         TIMESTAMPTZ  NOT NULL,
    is_user_key  BOOLEAN      NOT NULL,
    provider     VARCHAR(64),
    model        VARCHAR(128),
    request_count BIGINT      NOT NULL DEFAULT 0,
    total_tokens  BIGINT      NOT NULL DEFAULT 0,
    error_count   BIGINT      NOT NULL DEFAULT 0,
    avg_latency_ms DOUBLE PRECISION NOT NULL DEFAULT 0,
    PRIMARY KEY (key_id, hour, model)
);

CREATE INDEX idx_usage_hourly_time ON key_usage_hourly(hour DESC);

-- ============================================================
-- Materialized view: current RPM (refreshed by application)
-- ============================================================
CREATE OR REPLACE VIEW key_current_rpm AS
SELECT
    key_id,
    COUNT(*)::integer AS rpm
FROM usage_records
WHERE timestamp > now() - INTERVAL '1 minute'
GROUP BY key_id;

-- ============================================================
-- Helper: clean old records (run as cron job)
-- ============================================================
-- DELETE FROM usage_records WHERE timestamp < now() - INTERVAL '90 days';
