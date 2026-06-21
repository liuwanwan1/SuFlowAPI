use serde::Deserialize;
use crate::crypto::{EnvelopeCrypto, LocalKms, Kms};
use std::sync::Arc;

#[derive(Clone, Debug, Deserialize)]
pub struct AppConfig {
    pub server_host: String,
    pub server_port: u16,
    pub server_workers: usize,
    pub admin_api_key: String,
    /// AES-256-GCM 加密密钥，用于加密 Provider Key（旧版，保留用于向后兼容解密）
    pub encryption_key: String,
    /// 主密钥，用于 HKDF 派生 KEK（信封加密）
    pub master_key: String,
    pub database_url: String,
    pub request_timeout: u64,
    pub connect_timeout: u64,
    pub default_rate_limit_rpm: u32,
    pub default_rate_limit_tpm: u32,
    /// 逗号分隔的允许 CORS origin 列表，空字符串表示允许所有
    pub cors_allowed_origins: String,
    /// 数据库连接池最大连接数
    pub db_max_connections: u32,
    /// Redis 连接 URL
    pub redis_url: String,
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        dotenvy::dotenv().ok();

        let admin_api_key = env_default("ADMIN_API_KEY", "change-me");

        // 启动时校验 admin_api_key 强度
        if admin_api_key == "change-me" || admin_api_key == "change-me-to-a-random-string" {
            panic!("ADMIN_API_KEY 不能使用默认值，请在 .env 中设置一个强密钥");
        }
        if admin_api_key.len() < 16 {
            panic!("ADMIN_API_KEY 长度不能少于 16 个字符，当前长度: {}", admin_api_key.len());
        }

        let encryption_key = std::env::var("ENCRYPTION_KEY")
            .unwrap_or_else(|_| panic!("ENCRYPTION_KEY 环境变量未设置，必须提供长度 >= 32 的加密密钥"));

        // 启动时校验 encryption_key
        if encryption_key == "change-me-to-a-32-byte-encryption-key" {
            panic!("ENCRYPTION_KEY 不能使用示例默认值，请在 .env 中设置一个强随机密钥");
        }
        if encryption_key.len() < 32 {
            panic!("ENCRYPTION_KEY 长度不能少于 32 个字符，当前长度: {}", encryption_key.len());
        }

        let master_key = std::env::var("MASTER_KEY")
            .unwrap_or_else(|_| {
                tracing::warn!("MASTER_KEY 未设置，使用 ENCRYPTION_KEY 作为主密钥（建议单独设置 MASTER_KEY）");
                encryption_key.clone()
            });

        // 校验 master_key 强度
        if master_key == "change-me-to-a-32-byte-master-key" {
            panic!("MASTER_KEY 不能使用示例默认值，请在 .env 中设置一个强随机密钥");
        }
        if master_key.len() < 32 {
            panic!("MASTER_KEY 长度不能少于 32 个字符，当前长度: {}", master_key.len());
        }

        Ok(Self {
            server_host: env_default("SERVER_HOST", "0.0.0.0"),
            server_port: env_default("SERVER_PORT", "9876").parse()?,
            server_workers: env_default("SERVER_WORKERS", "4").parse()?,
            admin_api_key,
            encryption_key,
            master_key,
            database_url: env_default("DATABASE_URL", "postgres://suflow:suflow@localhost:5432/suflow_api"),
            request_timeout: env_default("REQUEST_TIMEOUT", "120").parse()?,
            connect_timeout: env_default("CONNECT_TIMEOUT", "10").parse()?,
            default_rate_limit_rpm: env_default("DEFAULT_RATE_LIMIT_RPM", "60").parse()?,
            default_rate_limit_tpm: env_default("DEFAULT_RATE_LIMIT_TPM", "100000").parse()?,
            cors_allowed_origins: env_default("CORS_ALLOWED_ORIGINS", ""),
            db_max_connections: env_default("DB_MAX_CONNECTIONS", "20").parse()?,
            redis_url: env_default("REDIS_URL", "redis://127.0.0.1:6379"),
        })
    }

    /// 将 encryption_key 转为 [u8; 32] 用于旧版 AES-256-GCM 解密（向后兼容）
    pub fn encryption_key_bytes(&self) -> [u8; 32] {
        let mut key = [0u8; 32];
        let bytes = self.encryption_key.as_bytes();
        key[..32].copy_from_slice(&bytes[..32]);
        key
    }

    /// 创建信封加密引擎
    /// 使用 HKDF 从 MASTER_KEY 派生 KEK，支持密钥轮换
    pub fn create_envelope_crypto(&self) -> EnvelopeCrypto {
        let kms: Arc<dyn Kms> = Arc::new(
            LocalKms::new(&self.master_key)
                .expect("Failed to initialize KMS from MASTER_KEY")
        );
        EnvelopeCrypto::new(kms)
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.server_host, self.server_port)
    }
}

fn env_default<T: Into<String>>(key: &str, default: T) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}
