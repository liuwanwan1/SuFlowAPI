-- Add expires_at to user_keys
ALTER TABLE user_keys ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ;

-- Index for fast expiry checks
CREATE INDEX IF NOT EXISTS idx_user_keys_expires ON user_keys(expires_at) WHERE expires_at IS NOT NULL;
