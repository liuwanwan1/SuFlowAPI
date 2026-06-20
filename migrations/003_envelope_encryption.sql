-- 信封加密支持：添加加密版本字段和密钥轮换审计表

-- Provider Keys: 添加加密版本标记（用于识别信封加密 vs 旧版加密）
ALTER TABLE provider_keys ADD COLUMN IF NOT EXISTS encryption_version SMALLINT NOT NULL DEFAULT 0;
COMMENT ON COLUMN provider_keys.encryption_version IS '0=旧版AES-256-GCM直连, 1=信封加密(KEK+DEK)';

-- 创建索引，便于批量迁移旧数据
CREATE INDEX IF NOT EXISTS idx_provider_keys_encryption_version ON provider_keys(encryption_version) WHERE encryption_version = 0;

-- 密钥轮换审计日志
CREATE TABLE IF NOT EXISTS key_rotation_log (
    id              BIGSERIAL PRIMARY KEY,
    rotation_type   VARCHAR(32)  NOT NULL,  -- 'kek_rotation' | 'dek_re_encrypt' | 'migration'
    old_kek_version SMALLINT,
    new_kek_version SMALLINT,
    affected_keys   INTEGER      NOT NULL DEFAULT 0,
    status          VARCHAR(16)  NOT NULL DEFAULT 'started',  -- 'started' | 'completed' | 'failed'
    started_at      TIMESTAMPTZ  NOT NULL DEFAULT now(),
    completed_at    TIMESTAMPTZ,
    error_msg       TEXT
);

CREATE INDEX IF NOT EXISTS idx_rotation_log_status ON key_rotation_log(status) WHERE status = 'started';
CREATE INDEX IF NOT EXISTS idx_rotation_log_time   ON key_rotation_log(started_at DESC);
