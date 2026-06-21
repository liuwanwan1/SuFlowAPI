-- Security hardening follow-up migration
--
-- New User Keys are stored as SHA-256 hashes in key_hash. The legacy `key`
-- column is kept nullable for deployments that still need to migrate old rows.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM information_schema.columns
        WHERE table_name = 'user_keys'
          AND column_name = 'key'
    ) THEN
        ALTER TABLE user_keys ALTER COLUMN key DROP NOT NULL;
        COMMENT ON COLUMN user_keys.key IS 'Legacy plaintext user key column; keep NULL for newly-created keys and remove after migrating old rows to key_hash.';
    END IF;
END $$;
