-- User Key 哈希存储：添加 key_hash 列替代明文 key 列
ALTER TABLE user_keys ADD COLUMN IF NOT EXISTS key_hash VARCHAR(64);

-- 为 key_hash 创建唯一索引
CREATE UNIQUE INDEX IF NOT EXISTS idx_user_keys_key_hash ON user_keys(key_hash) WHERE key_hash IS NOT NULL;

-- 注意：需要通过应用层迁移现有数据（对已有 key 计算 SHA-256 哈希写入 key_hash）
-- 迁移完成后可删除旧 key 列：
-- ALTER TABLE user_keys DROP COLUMN key;
