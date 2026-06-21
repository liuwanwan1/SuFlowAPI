use crate::config::AppConfig;
use crate::crypto::EnvelopeCrypto;
use crate::models::{AddKeyRequest, ApiKey, KeyInfo, KeyStatsSnapshot, PoolStatus, UpdateKeyRequest, uuid_or_err};
use crate::redis::RedisCache;
use chrono::Utc;
use dashmap::DashMap;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

/// 内存中的 Key 计数器，用于原子化 Key 选择
struct KeyCounter {
    /// 当前分钟内的请求计数
    current_count: u32,
    /// 当前分钟起始时间（Unix 秒）
    minute_start: i64,
    /// 该 Key 的 RPM 限制
    rpm_limit: u32,
}

/// 缓存中已解密的 Key 信息
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CachedKey {
    key_id: String,
    encrypted_key: String,
    encryption_version: i16,
    base_url: Option<String>,
    rpm_limit: u32,
    tpm_limit: u32,
    provider: String,
    enabled: bool,
}

/// Provider key management backed by PostgreSQL + 内存计数器 + 信封加密 + Redis 缓存.
#[derive(Clone)]
pub struct KeyPool {
    db: PgPool,
    config: AppConfig,
    /// 信封加密引擎
    envelope: EnvelopeCrypto,
    /// 内存 RPM 计数器: key_id -> KeyCounter
    counters: Arc<DashMap<String, KeyCounter>>,
    /// 已解密 Key 缓存: provider -> Vec<CachedKey>
    cached_keys: Arc<DashMap<String, Vec<CachedKey>>>,
    /// Redis 二级缓存（可选，支持多实例共享）
    redis: Option<RedisCache>,
}

impl KeyPool {
    pub fn new(db: PgPool, config: AppConfig, redis: Option<RedisCache>) -> Self {
        let envelope = config.create_envelope_crypto();
        info!(
            kek_version = envelope.kms_current_kek_version(),
            "KeyPool initialized with envelope encryption"
        );
        Self {
            db,
            config,
            envelope,
            counters: Arc::new(DashMap::new()),
            cached_keys: Arc::new(DashMap::new()),
            redis,
        }
    }

    /// 从 DB 加载并解密所有 Key 到缓存（同时写入 Redis）
    pub async fn refresh_cache(&self) -> Result<(), sqlx::Error> {
        let rows = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, provider, key, base_url, label, enabled, rpm_limit, tpm_limit, created_at, encryption_version
             FROM provider_keys"
        ).fetch_all(&self.db).await?;

        let mut by_provider: std::collections::HashMap<String, Vec<CachedKey>> = std::collections::HashMap::new();

        for row in &rows {
            let cached = CachedKey {
                key_id: row.id.to_string(),
                encrypted_key: row.key.clone(),
                encryption_version: row.encryption_version,
                base_url: row.base_url.clone(),
                rpm_limit: row.rpm_limit as u32,
                tpm_limit: row.tpm_limit as u32,
                provider: row.provider.clone(),
                enabled: row.enabled,
            };
            by_provider.entry(row.provider.clone()).or_default().push(cached);
        }

        // 原子替换本地缓存
        self.cached_keys.clear();
        for (provider, keys) in &by_provider {
            self.cached_keys.insert(provider.clone(), keys.clone());
        }

        // 同步写入 Redis 二级缓存（TTL 10 分钟）
        if let Some(ref redis) = self.redis {
            for (provider, keys) in &by_provider {
                let cache_key = RedisCache::provider_key_cache_key(provider);
                redis.set(&cache_key, keys, 600).await;
            }
        }

        info!(total_keys = rows.len(), "Key cache refreshed");
        Ok(())
    }

    /// 刷新指定 Provider 的缓存
    async fn refresh_provider_cache(&self, provider: &str) {
        if let Err(e) = self.refresh_cache().await {
            warn!(provider, error = %e, "刷新 Provider 缓存失败");
        }
    }

    // ── CRUD ──

    pub async fn add_key(&self, req: AddKeyRequest) -> Result<KeyInfo, sqlx::Error> {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let rpm = if req.rpm_limit > 0 { req.rpm_limit } else { self.config.default_rate_limit_rpm };
        let tpm = if req.tpm_limit > 0 { req.tpm_limit } else { self.config.default_rate_limit_tpm };

        // 使用信封加密 Provider Key
        let encrypted_key = self.envelope.encrypt(&req.key)
            .map_err(|e| sqlx::Error::Protocol(format!("信封加密失败: {}", e)))?;

        sqlx::query(
            "INSERT INTO provider_keys (id, provider, key, base_url, label, enabled, rpm_limit, tpm_limit, created_at, encryption_version)
             VALUES ($1, $2, $3, $4, $5, true, $6, $7, $8, 1)"
        )
        .bind(id).bind(&req.provider).bind(&encrypted_key).bind(&req.base_url)
        .bind(&req.label).bind(rpm as i32).bind(tpm as i32).bind(now)
        .execute(&self.db).await?;

        info!(key_id = %id, provider = %req.provider, "Provider key added (envelope encrypted)");
        self.refresh_provider_cache(&req.provider).await;
        Ok(self.key_info(&id.to_string()).await?)
    }

    pub async fn remove_key(&self, id: &str) -> Result<bool, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        // 先获取 provider 以便刷新缓存
        let provider: Option<(String,)> = sqlx::query_as(
            "SELECT provider FROM provider_keys WHERE id = $1"
        ).bind(parsed).fetch_optional(&self.db).await?;
        let rows = sqlx::query("DELETE FROM provider_keys WHERE id = $1").bind(parsed).execute(&self.db).await?;
        self.counters.remove(id);
        if rows.rows_affected() > 0 {
            info!(key_id = %id, "Provider key removed");
            if let Some((p,)) = provider {
                // 清除 Redis 缓存
                if let Some(ref redis) = self.redis {
                    redis.del(&RedisCache::provider_key_cache_key(&p)).await;
                }
                self.refresh_provider_cache(&p).await;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn update_key(&self, id: &str, req: UpdateKeyRequest) -> Result<Option<KeyInfo>, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        let row = sqlx::query_as::<_, (Uuid, String)>("SELECT id, provider FROM provider_keys WHERE id = $1").bind(parsed).fetch_optional(&self.db).await?;
        if row.is_none() { return Ok(None); }
        let provider = row.unwrap().1;

        sqlx::query(
            "UPDATE provider_keys SET
                enabled   = COALESCE($1, enabled),
                rpm_limit = COALESCE($2, rpm_limit),
                tpm_limit = COALESCE($3, tpm_limit),
                label     = COALESCE($4, label)
             WHERE id = $5"
        )
        .bind(req.enabled)
        .bind(req.rpm_limit.map(|v| v as i32))
        .bind(req.tpm_limit.map(|v| v as i32))
        .bind(&req.label)
        .bind(parsed)
        .execute(&self.db).await?;

        // 更新内存计数器的 rpm_limit
        if let Some(rpm) = req.rpm_limit {
            if let Some(mut counter) = self.counters.get_mut(id) {
                counter.rpm_limit = rpm;
            }
        }

        // 清除 Redis 缓存并刷新
        if let Some(ref redis) = self.redis {
            redis.del(&RedisCache::provider_key_cache_key(&provider)).await;
        }
        self.refresh_provider_cache(&provider).await;
        Ok(Some(self.key_info(id).await?))
    }

    // ── Selection ──

    /// 选择最优 Key：优先从本地缓存选择，本地未命中尝试 Redis，最后查 DB
    /// 所有 Key 满载时返回 None，调用方应返回 429
    pub async fn select_key(&self, provider: &str) -> Option<(String, String, Option<String>)> {
        // 确保缓存中有该 Provider 的数据
        if !self.cached_keys.contains_key(provider) {
            // 尝试从 Redis 加载
            if let Some(ref redis) = self.redis {
                let cache_key = RedisCache::provider_key_cache_key(provider);
                if let Some(keys) = redis.get::<Vec<CachedKey>>(&cache_key).await {
                    self.cached_keys.insert(provider.to_string(), keys);
                } else {
                    // Redis 也没有，刷新 DB
                    self.refresh_provider_cache(provider).await;
                }
            } else {
                self.refresh_provider_cache(provider).await;
            }
        }

        // 收集可用的 Key（克隆以避免生命周期问题）
        let enabled_keys: Vec<CachedKey> = self.cached_keys.get(provider)
            .map(|keys| keys.value().iter().filter(|k| k.enabled).cloned().collect())
            .unwrap_or_default();

        if enabled_keys.is_empty() {
            return None;
        }

        let now_secs = Utc::now().timestamp();
        let minute_start = (now_secs / 60) * 60;
        let mut candidates: Vec<(CachedKey, f64)> = Vec::new();

        for ck in &enabled_keys {
            let key_id = &ck.key_id;
            let rpm_limit = ck.rpm_limit;

            // 原子地获取或创建计数器，仅计算利用率。真正选中后才递增。
            let util = {
                let mut counter = self.counters.entry(key_id.clone()).or_insert(KeyCounter {
                    current_count: 0,
                    minute_start,
                    rpm_limit,
                });

                // 如果跨分钟，重置计数器
                if counter.minute_start != minute_start {
                    counter.minute_start = minute_start;
                    counter.current_count = 0;
                }

                let util = if rpm_limit > 0 {
                    counter.current_count as f64 / rpm_limit as f64
                } else {
                    0.0
                };

                if util < 1.0 {
                    util
                } else {
                    continue
                }
            };

            candidates.push((ck.clone(), util));
        }

        candidates.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let legacy_key = self.config.encryption_key_bytes();

        for (ck, util) in candidates {
            let decrypted_key = match self.decrypt_provider_key(&ck.encrypted_key, ck.encryption_version, &legacy_key) {
                Some(k) => k,
                None => continue,
            };

            let mut counter = self.counters.entry(ck.key_id.clone()).or_insert(KeyCounter {
                current_count: 0,
                minute_start,
                rpm_limit: ck.rpm_limit,
            });
            if counter.minute_start != minute_start {
                counter.minute_start = minute_start;
                counter.current_count = 0;
            }
            let current_util = if ck.rpm_limit > 0 {
                counter.current_count as f64 / ck.rpm_limit as f64
            } else {
                0.0
            };
            if current_util >= 1.0 {
                continue;
            }
            counter.current_count += 1;

            info!(key_id = %ck.key_id, provider, util = format!("{:.2}", util), "Key selected via encrypted cache + in-memory counter");
            return Some((ck.key_id, decrypted_key, ck.base_url));
        }

        None
    }

    /// 请求完成后递减计数器（用于请求失败时回退）
    pub fn release_key(&self, key_id: &str) {
        if let Some(mut counter) = self.counters.get_mut(key_id) {
            if counter.current_count > 0 {
                counter.current_count -= 1;
            }
        }
    }

    pub async fn get_key(&self, id: &str) -> Option<ApiKey> {
        let parsed = uuid_or_err(id).ok()?;
        let row = sqlx::query_as::<_, ApiKeyRow>("SELECT id, provider, key, base_url, label, enabled, rpm_limit, tpm_limit, created_at, encryption_version FROM provider_keys WHERE id = $1")
            .bind(parsed).fetch_optional(&self.db).await.ok()??;
        let enc_version = row.encryption_version;
        let mut api_key: ApiKey = row.into();
        let legacy_key = self.config.encryption_key_bytes();
        api_key.key = self.decrypt_provider_key(&api_key.key, enc_version, &legacy_key)?;
        Some(api_key)
    }

    pub async fn find_by_key(&self, key: &str) -> Option<String> {
        sqlx::query_as::<_, (Uuid,)>("SELECT id FROM provider_keys WHERE key = $1 AND enabled = true")
            .bind(key).fetch_optional(&self.db).await.ok()?.map(|r| r.0.to_string())
    }

    // ── Status ──

    pub async fn status(&self) -> Result<PoolStatus, sqlx::Error> {
        let keys: Vec<KeyInfo> = self.all_key_infos().await?;
        let active = keys.iter().filter(|k| k.enabled).count();
        Ok(PoolStatus { total_keys: keys.len(), active_keys: active, keys })
    }

    /// 获取加密状态统计
    pub async fn encryption_status(&self) -> Result<EncryptionStatus, sqlx::Error> {
        let total: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_keys")
            .fetch_one(&self.db).await?;
        let legacy: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_keys WHERE encryption_version = 0")
            .fetch_one(&self.db).await?;
        let envelope: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM provider_keys WHERE encryption_version = 1")
            .fetch_one(&self.db).await?;

        Ok(EncryptionStatus {
            total_keys: total.0 as u32,
            legacy_encrypted: legacy.0 as u32,
            envelope_encrypted: envelope.0 as u32,
            current_kek_version: self.envelope.kms_current_kek_version(),
        })
    }

    /// 批量迁移旧版加密数据到信封加密
    pub async fn migrate_to_envelope(&self) -> Result<MigrationResult, sqlx::Error> {
        let legacy_key = self.config.encryption_key_bytes();

        let rows = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT id, key FROM provider_keys WHERE encryption_version = 0"
        ).fetch_all(&self.db).await?;

        let total = rows.len();
        let mut migrated = 0u32;
        let mut failed = 0u32;

        for (id, encrypted_key) in &rows {
            // 用旧版密钥解密
            let plaintext = match self.envelope.decrypt(encrypted_key, Some(&legacy_key)) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(key_id = %id, error = %e, "Migration: failed to decrypt legacy key");
                    failed += 1;
                    continue;
                }
            };

            // 用信封加密重新加密
            let new_encrypted = match self.envelope.encrypt(&plaintext) {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!(key_id = %id, error = %e, "Migration: failed to re-encrypt with envelope");
                    failed += 1;
                    continue;
                }
            };

            // 更新数据库
            sqlx::query(
                "UPDATE provider_keys SET key = $1, encryption_version = 1 WHERE id = $2"
            )
            .bind(&new_encrypted).bind(id)
            .execute(&self.db).await?;

            migrated += 1;
        }

        info!(total, migrated, failed, "Migration to envelope encryption completed");

        // 记录审计日志
        sqlx::query(
            "INSERT INTO key_rotation_log (rotation_type, old_kek_version, new_kek_version, affected_keys, status, completed_at)
             VALUES ('migration', 0, $1, $2, $3, now())"
        )
        .bind(self.envelope.kms_current_kek_version() as i16)
        .bind(migrated as i32)
        .bind(if failed == 0 { "completed" } else { "completed_with_errors" })
        .execute(&self.db).await?;

        // 迁移后刷新缓存
        self.refresh_provider_cache("*").await;

        Ok(MigrationResult { total, migrated, failed })
    }

    async fn all_key_infos(&self) -> Result<Vec<KeyInfo>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, provider, key, base_url, label, enabled, rpm_limit, tpm_limit, created_at, encryption_version FROM provider_keys ORDER BY created_at DESC"
        ).fetch_all(&self.db).await?;
        let mut infos = Vec::new();
        for row in rows {
            let stats = self.key_stats(&row.id.to_string()).await?;
            infos.push(self.make_info(&row.into(), &stats));
        }
        Ok(infos)
    }

    async fn key_info(&self, id: &str) -> Result<KeyInfo, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        let row = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, provider, key, base_url, label, enabled, rpm_limit, tpm_limit, created_at, encryption_version FROM provider_keys WHERE id = $1"
        ).bind(parsed).fetch_one(&self.db).await?;
        let stats = self.key_stats(id).await?;
        Ok(self.make_info(&row.into(), &stats))
    }

    async fn key_stats(&self, id: &str) -> Result<KeyStatsSnapshot, sqlx::Error> {
        // 限制查询范围为近 30 天，避免全表扫描
        let total: (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(COUNT(*),0), COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '30 days'"
        ).bind(id).fetch_one(&self.db).await?;
        let current_rpm: (i64,) = sqlx::query_as(
            "SELECT COALESCE(COUNT(*),0) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '1 minute'"
        ).bind(id).fetch_one(&self.db).await?;
        Ok(KeyStatsSnapshot { total_requests: total.0 as u64, total_tokens: total.1 as u64, current_rpm: current_rpm.0 as u32 })
    }

    fn make_info(&self, key: &ApiKey, stats: &KeyStatsSnapshot) -> KeyInfo {
        KeyInfo {
            id: key.id.clone(), provider: key.provider.clone(), base_url: key.base_url.clone(), label: key.label.clone(),
            enabled: key.enabled, rpm_limit: key.rpm_limit, tpm_limit: key.tpm_limit,
            stats: stats.clone(),
        }
    }

    /// 解密 Provider Key，兼容信封加密和旧版格式
    /// 解密失败时返回 None，调用方应跳过该 Key
    fn decrypt_provider_key(&self, encrypted: &str, version: i16, legacy_key: &[u8; 32]) -> Option<String> {
        match version {
            1 => {
                // 信封加密格式
                self.envelope.decrypt(encrypted, Some(legacy_key))
                    .map_err(|e| {
                        tracing::error!(error = %e, "信封解密 Provider Key 失败");
                        e
                    }).ok()
            }
            0 | _ => {
                // 旧版 AES-256-GCM 直连格式
                self.envelope.decrypt(encrypted, Some(legacy_key))
                    .map_err(|e| {
                        tracing::error!(error = %e, version, "解密 Provider Key 失败");
                        e
                    }).ok()
            }
        }
    }
}

// ── 辅助类型 ──

#[derive(Debug)]
pub struct EncryptionStatus {
    pub total_keys: u32,
    pub legacy_encrypted: u32,
    pub envelope_encrypted: u32,
    pub current_kek_version: u8,
}

#[derive(Debug)]
pub struct MigrationResult {
    pub total: usize,
    pub migrated: u32,
    pub failed: u32,
}

// ── Row type for query ──
#[derive(sqlx::FromRow)]
struct ApiKeyRow {
    id: Uuid, provider: String, key: String, base_url: Option<String>,
    label: String, enabled: bool, rpm_limit: i32, tpm_limit: i32,
    created_at: chrono::DateTime<Utc>,
    encryption_version: i16,
}

impl From<ApiKeyRow> for ApiKey {
    fn from(r: ApiKeyRow) -> Self {
        ApiKey {
            id: r.id.to_string(), provider: r.provider, key: r.key, base_url: r.base_url,
            label: r.label, enabled: r.enabled,
            rpm_limit: r.rpm_limit as u32, tpm_limit: r.tpm_limit as u32,
            created_at: r.created_at,
        }
    }
}
