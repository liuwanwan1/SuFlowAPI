use crate::models::{
    CreateUserKeyRequest, UpdateUserKeyRequest, UserKey, UserKeyInfo, UserKeyStatsSnapshot,
    mask_key, uuid_or_err,
};
use crate::redis::RedisCache;
use chrono::{Datelike, Local, NaiveDate, Utc};
use constant_time_eq::constant_time_eq;
use sha2::{Sha256, Digest};
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

/// User key management backed by PostgreSQL + Redis cache.
#[derive(Clone)]
pub struct UserKeyPool {
    db: PgPool,
    redis: Option<RedisCache>,
}

impl UserKeyPool {
    pub fn new(db: PgPool, redis: Option<RedisCache>) -> Self {
        Self { db, redis }
    }

    // ── CRUD ──

    pub async fn create_key(&self, req: CreateUserKeyRequest) -> Result<UserKeyInfo, sqlx::Error> {
        let id = Uuid::new_v4();
        let key = format!("suflow-{}", Uuid::new_v4().to_string().replace('-', ""));
        let key_hash = hash_key(&key);
        let now = Utc::now();
        let providers: Vec<String> = req.allowed_providers;

        sqlx::query(
            "INSERT INTO user_keys (id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at)
             VALUES ($1, $2, $3, true, $4, $5, $6, $7, $8)"
        )
        .bind(id).bind(&key_hash).bind(&req.label).bind(&providers)
        .bind(req.daily_token_limit as i64).bind(req.monthly_token_limit as i64).bind(now)
        .bind(req.expires_at)
        .execute(&self.db).await?;

        info!(user_key_id = %id, "User key created");
        // 返回包含明文 Key 的信息（仅此一次可见）
        let mut info = self.get_info(&id.to_string()).await?;
        info.key = Some(key.clone());
        info.key_masked = mask_key(&key);
        Ok(info)
    }

    pub async fn delete_key(&self, id: &str) -> Result<bool, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        let rows = sqlx::query("DELETE FROM user_keys WHERE id = $1").bind(parsed).execute(&self.db).await?;

        // 删除时清除 Redis 缓存
        if rows.rows_affected() > 0 {
            self.invalidate_user_key_cache(id).await;
        }

        Ok(rows.rows_affected() > 0)
    }

    pub async fn update_key(&self, id: &str, req: UpdateUserKeyRequest) -> Result<Option<UserKeyInfo>, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        let exists = sqlx::query_as::<_, (Uuid,)>("SELECT id FROM user_keys WHERE id = $1").bind(parsed).fetch_optional(&self.db).await?;
        if exists.is_none() { return Ok(None); }

        // 将 Option<Option<DateTime>> 拆分为两个参数：
        // update_expires: 是否更新 expires_at（外层 Some 表示要更新）
        // new_expires: 新的过期时间值（内层 None 表示清除）
        let (update_expires, new_expires) = match req.expires_at {
            Some(inner) => (true, inner),   // 要更新，inner 为 None 则清除
            None => (false, None),           // 不更新
        };

        sqlx::query(
            "UPDATE user_keys SET
                enabled             = COALESCE($1, enabled),
                label               = COALESCE($2, label),
                allowed_providers   = COALESCE($3, allowed_providers),
                daily_token_limit   = COALESCE($4, daily_token_limit),
                monthly_token_limit = COALESCE($5, monthly_token_limit),
                expires_at          = CASE WHEN $6 THEN $7 ELSE expires_at END
             WHERE id = $8"
        )
        .bind(req.enabled)
        .bind(&req.label)
        .bind(&req.allowed_providers)
        .bind(req.daily_token_limit.map(|v| v as i64))
        .bind(req.monthly_token_limit.map(|v| v as i64))
        .bind(update_expires)
        .bind(new_expires)
        .bind(parsed)
        .execute(&self.db).await?;

        // 更新时清除 Redis 缓存
        self.invalidate_user_key_cache(id).await;

        self.get_info(id).await.map(Some)
    }

    pub async fn get_info(&self, id: &str) -> Result<UserKeyInfo, sqlx::Error> {
        let parsed = uuid_or_err(id)?;
        let row = sqlx::query_as::<_, UserKeyRow>(
            "SELECT id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at FROM user_keys WHERE id = $1"
        ).bind(parsed).fetch_one(&self.db).await?;
        let stats = self.get_stats(id).await.unwrap_or_default();
        Ok(make_info(&row.into(), &stats))
    }

    pub async fn list_keys(&self) -> Result<Vec<UserKeyInfo>, sqlx::Error> {
        let rows = sqlx::query_as::<_, UserKeyRow>(
            "SELECT id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at FROM user_keys ORDER BY created_at DESC"
        ).fetch_all(&self.db).await?;

        if rows.is_empty() {
            return Ok(Vec::new());
        }

        // 批量查询所有 user key 的统计信息，避免 N+1
        let stats_map = self.batch_user_key_stats().await?;

        let infos = rows.into_iter().map(|row| {
            let key: UserKey = row.into();
            let stats = stats_map.get(&key.id).cloned().unwrap_or_default();
            make_info(&key, &stats)
        }).collect();

        Ok(infos)
    }

    // ── Auth (Redis 缓存) ──

    /// 认证 User Key：优先从 Redis 缓存读取，缓存未命中时查 DB 并回填
    pub async fn authenticate(&self, key: &str) -> Option<UserKey> {
        let key_hash = hash_key(key);

        // 1. 尝试从 Redis 缓存读取
        if let Some(ref redis) = self.redis {
            let cache_key = RedisCache::user_key_cache_key(&key_hash);
            if let Some(cached) = redis.get::<UserKey>(&cache_key).await {
                // 使用常量时间比较防止时序攻击
                if !constant_time_eq(key_hash.as_bytes(), cached.key.as_bytes()) {
                    return None;
                }
                // 检查是否过期（缓存可能在 TTL 内过期）
                if let Some(expires) = cached.expires_at {
                    if expires < Utc::now() {
                        redis.del(&cache_key).await;
                        // 继续走 DB 查询
                    } else {
                        return Some(cached);
                    }
                } else {
                    return Some(cached);
                }
            }
        }

        // 2. 缓存未命中，查 DB
        let row = sqlx::query_as::<_, UserKeyRow>(
            "SELECT id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at FROM user_keys WHERE key_hash = $1 AND enabled = true AND (expires_at IS NULL OR expires_at > now())"
        ).bind(&key_hash).fetch_optional(&self.db).await.ok()??;

        // 使用常量时间比较防止时序攻击
        if !constant_time_eq(key_hash.as_bytes(), row.key_hash.as_bytes()) {
            return None;
        }

        let user_key: UserKey = row.into();

        // 3. 回填 Redis 缓存（TTL 5 分钟）
        if let Some(ref redis) = self.redis {
            let cache_key = RedisCache::user_key_cache_key(&key_hash);
            redis.set(&cache_key, &user_key, 300).await;
        }

        Some(user_key)
    }

    pub fn can_use_provider(&self, user_key: &UserKey, provider: &str) -> bool {
        // allowed_providers 为空时默认拒绝所有 Provider（安全默认值）
        // Admin 必须显式配置允许的 Provider 列表
        !user_key.allowed_providers.is_empty()
            && user_key.allowed_providers.iter().any(|p| p.eq_ignore_ascii_case(provider))
    }

    // ── Quota (Redis 原子计数) ──

    /// 配额检查：优先使用 Redis 原子计数，回退到 DB 聚合查询
    pub async fn check_quota(&self, user_key_id: &str, estimated_tokens: u32) -> Result<QuotaCheck, sqlx::Error> {
        let today = Local::now().date_naive();
        let month_start = NaiveDate::from_ymd_opt(today.year() as i32, today.month(), 1).unwrap();

        let row = sqlx::query_as::<_, UserKeyRow>(
            "SELECT id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at FROM user_keys WHERE id = $1"
        ).bind(uuid_or_err(user_key_id)?).fetch_one(&self.db).await?;

        let tokens = estimated_tokens as i64;

        // 尝试使用 Redis 原子计数
        if let Some(ref redis) = self.redis {
            let date_str = today.format("%Y-%m-%d").to_string();
            let month_str = today.format("%Y-%m").to_string();

            let daily_key = RedisCache::quota_daily_key(user_key_id, &date_str);
            let monthly_key = RedisCache::quota_monthly_key(user_key_id, &month_str);

            // 日配额：TTL 到当天结束（最多 86400 秒）
            let secs_until_midnight = 86400 - (Local::now().timestamp() % 86400) as u64;
            let daily_used = redis.incr(&daily_key, tokens, Some(secs_until_midnight)).await;

            // 月配额：TTL 到月底
            let days_in_month = NaiveDate::from_ymd_opt(
                if today.month() == 12 { today.year() + 1 } else { today.year() },
                if today.month() == 12 { 1 } else { today.month() + 1 },
                1,
            ).unwrap().signed_duration_since(today).num_days() as u64;
            let secs_until_month_end = days_in_month * 86400;
            let monthly_used = redis.incr(&monthly_key, tokens, Some(secs_until_month_end)).await;

            if let (Some(daily), Some(monthly)) = (daily_used, monthly_used) {
                let daily_ok = daily <= row.daily_token_limit;
                let monthly_ok = monthly <= row.monthly_token_limit;

                // 如果超出配额，需要回退刚才的递增
                if !daily_ok || !monthly_ok {
                    // 回退递增
                    let _ = redis.incr(&daily_key, -tokens, None).await;
                    let _ = redis.incr(&monthly_key, -tokens, None).await;
                }

                return Ok(QuotaCheck {
                    allowed: daily_ok && monthly_ok,
                    daily_remaining: (row.daily_token_limit - daily.min(row.daily_token_limit)).max(0) as u64,
                    monthly_remaining: (row.monthly_token_limit - monthly.min(row.monthly_token_limit)).max(0) as u64,
                });
            }
        }

        // 回退：DB 聚合查询
        let today_used: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND is_user_key = true AND timestamp >= $2"
        ).bind(user_key_id).bind(today).fetch_one(&self.db).await?;
        let month_used: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND is_user_key = true AND timestamp >= $2"
        ).bind(user_key_id).bind(month_start).fetch_one(&self.db).await?;

        let daily_ok = today_used.0 + tokens <= row.daily_token_limit;
        let monthly_ok = month_used.0 + tokens <= row.monthly_token_limit;

        Ok(QuotaCheck {
            allowed: daily_ok && monthly_ok,
            daily_remaining: (row.daily_token_limit - today_used.0).max(0) as u64,
            monthly_remaining: (row.monthly_token_limit - month_used.0).max(0) as u64,
        })
    }

    /// 请求完成后递增 Redis 配额计数（与 usage_tracker.record 配合使用）
    pub async fn incr_quota_usage(&self, user_key_id: &str, tokens: i32) {
        if let Some(ref redis) = self.redis {
            let today = Local::now().date_naive();
            let date_str = today.format("%Y-%m-%d").to_string();
            let month_str = today.format("%Y-%m").to_string();

            let daily_key = RedisCache::quota_daily_key(user_key_id, &date_str);
            let monthly_key = RedisCache::quota_monthly_key(user_key_id, &month_str);

            let _ = redis.incr(&daily_key, tokens as i64, None).await;
            let _ = redis.incr(&monthly_key, tokens as i64, None).await;
        }
    }

    pub async fn get_stats(&self, id: &str) -> Result<UserKeyStatsSnapshot, sqlx::Error> {
        let today = Local::now().date_naive();
        let month_start = NaiveDate::from_ymd_opt(today.year() as i32, today.month(), 1).unwrap();

        let total: (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(COUNT(*),0), COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND is_user_key = true"
        ).bind(id).fetch_one(&self.db).await?;
        let today_tokens: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND is_user_key = true AND timestamp >= $2"
        ).bind(id).bind(today).fetch_one(&self.db).await?;
        let month_tokens: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND is_user_key = true AND timestamp >= $2"
        ).bind(id).bind(month_start).fetch_one(&self.db).await?;
        let row = sqlx::query_as::<_, UserKeyRow>(
            "SELECT id, key_hash, label, enabled, allowed_providers, daily_token_limit, monthly_token_limit, created_at, expires_at FROM user_keys WHERE id = $1"
        ).bind(uuid_or_err(id)?).fetch_one(&self.db).await?;

        Ok(UserKeyStatsSnapshot {
            total_requests: total.0 as u64, total_tokens: total.1 as u64,
            today_tokens: today_tokens.0 as u64,
            daily_remaining: (row.daily_token_limit - today_tokens.0).max(0) as u64,
            monthly_remaining: (row.monthly_token_limit - month_tokens.0).max(0) as u64,
        })
    }

    /// 批量查询所有 user key 的统计信息，避免 N+1
    async fn batch_user_key_stats(&self) -> Result<std::collections::HashMap<String, UserKeyStatsSnapshot>, sqlx::Error> {
        let today = Local::now().date_naive();
        let month_start = NaiveDate::from_ymd_opt(today.year() as i32, today.month(), 1).unwrap();

        // 批量查询用量统计
        let usage_rows = sqlx::query_as::<_, (String, i64, i64, i64, i64)>(
            "SELECT
                key_id,
                COALESCE(COUNT(*), 0) AS total_requests,
                COALESCE(SUM(tokens), 0) AS total_tokens,
                COALESCE(SUM(CASE WHEN timestamp >= $1 THEN tokens ELSE 0 END), 0) AS today_tokens,
                COALESCE(SUM(CASE WHEN timestamp >= $2 THEN tokens ELSE 0 END), 0) AS month_tokens
             FROM usage_records
             WHERE is_user_key = true
             GROUP BY key_id"
        ).bind(today).bind(month_start).fetch_all(&self.db).await?;

        // 批量查询 user key 的限额
        let limit_rows = sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT id::text, daily_token_limit, monthly_token_limit FROM user_keys"
        ).fetch_all(&self.db).await?;

        let limits: std::collections::HashMap<String, (i64, i64)> = limit_rows.into_iter()
            .map(|(id, daily, monthly)| (id, (daily, monthly)))
            .collect();

        let mut stats_map = std::collections::HashMap::new();
        for (key_id, total_requests, total_tokens, today_tokens, month_tokens) in usage_rows {
            let (daily_limit, monthly_limit) = limits.get(&key_id).copied().unwrap_or((0, 0));
            stats_map.insert(key_id, UserKeyStatsSnapshot {
                total_requests: total_requests as u64,
                total_tokens: total_tokens as u64,
                today_tokens: today_tokens as u64,
                daily_remaining: (daily_limit - today_tokens).max(0) as u64,
                monthly_remaining: (monthly_limit - month_tokens).max(0) as u64,
            });
        }

        Ok(stats_map)
    }

    // ── Cache Invalidation ──

    /// 清除指定 User Key 的 Redis 缓存
    async fn invalidate_user_key_cache(&self, user_key_id: &str) {
        if let Some(ref redis) = self.redis {
            // 由于缓存 key 是 key_hash 而非 id，需要通过前缀扫描清除
            // 更高效的做法：维护 id -> key_hash 的映射
            // 这里简单处理：清除配额相关的缓存
            let date_str = Local::now().format("%Y-%m-%d").to_string();
            let month_str = Local::now().format("%Y-%m").to_string();
            redis.del(&RedisCache::quota_daily_key(user_key_id, &date_str)).await;
            redis.del(&RedisCache::quota_monthly_key(user_key_id, &month_str)).await;
            // 清除所有 user key 缓存（因为 key_hash 映射难以反向查找）
            redis.del_by_prefix("uk:").await;
        }
    }
}

#[derive(Debug)]
pub struct QuotaCheck {
    pub allowed: bool,
    pub daily_remaining: u64,
    pub monthly_remaining: u64,
}

#[derive(sqlx::FromRow)]
struct UserKeyRow {
    id: Uuid, key_hash: String, label: String, enabled: bool,
    allowed_providers: Vec<String>,
    daily_token_limit: i64, monthly_token_limit: i64,
    created_at: chrono::DateTime<Utc>,
    /// 过期时间，None 表示永不过期
    expires_at: Option<chrono::DateTime<Utc>>,
}

impl From<UserKeyRow> for UserKey {
    fn from(r: UserKeyRow) -> Self {
        UserKey {
            id: r.id.to_string(), key: r.key_hash.clone(), label: r.label, enabled: r.enabled,
            allowed_providers: r.allowed_providers,
            daily_token_limit: r.daily_token_limit as u64,
            monthly_token_limit: r.monthly_token_limit as u64,
            created_at: r.created_at,
            expires_at: r.expires_at,
        }
    }
}

fn make_info(key: &UserKey, stats: &UserKeyStatsSnapshot) -> UserKeyInfo {
    UserKeyInfo {
        id: key.id.clone(),
        key: None,
        key_masked: mask_key(&key.key),
        label: key.label.clone(),
        enabled: key.enabled,
        allowed_providers: key.allowed_providers.clone(),
        daily_token_limit: key.daily_token_limit,
        monthly_token_limit: key.monthly_token_limit,
        stats: stats.clone(),
        created_at: key.created_at,
        expires_at: key.expires_at,
    }
}

/// 对 User Key 进行 SHA-256 哈希，返回十六进制字符串
fn hash_key(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let result = hasher.finalize();
    hex::encode(result)
}
