use deadpool_redis::{Config, Pool, Runtime};
use redis::AsyncCommands;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::sync::Arc;

/// Redis 缓存管理器，封装连接池和通用缓存操作
#[derive(Clone)]
pub struct RedisCache {
    pool: Arc<Pool>,
}

impl RedisCache {
    /// 从 URL 创建 Redis 连接池
    pub fn new(url: &str) -> anyhow::Result<Self> {
        let cfg = Config::from_url(url);
        let pool = cfg.create_pool(Some(Runtime::Tokio1))?;
        Ok(Self {
            pool: Arc::new(pool),
        })
    }

    /// 获取连接（用于自定义命令）
    pub async fn conn(&self) -> Result<deadpool_redis::Connection, deadpool_redis::PoolError> {
        self.pool.get().await
    }

    // ── 通用缓存操作 ──

    /// 获取缓存（JSON 反序列化）
    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis get: 获取连接失败");
                return None;
            }
        };
        let raw: Option<String> = match redis::cmd("GET")
            .arg(key)
            .query_async::<String>(&mut conn)
            .await
        {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::debug!(key, error = %e, "Redis get: key 不存在或读取失败");
                None
            }
        };
        match raw {
            Some(json) => serde_json::from_str(&json).ok(),
            None => None,
        }
    }

    /// 设置缓存（JSON 序列化），带 TTL（秒）
    pub async fn set<T: Serialize>(&self, key: &str, value: &T, ttl_secs: u64) {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis set: 获取连接失败");
                return;
            }
        };
        let json = match serde_json::to_string(value) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis set: 序列化失败");
                return;
            }
        };
        if let Err(e) = redis::cmd("SET")
            .arg(key)
            .arg(&json)
            .arg("EX")
            .arg(ttl_secs)
            .query_async::<String>(&mut conn)
            .await
        {
            tracing::warn!(key, error = %e, "Redis set: 写入失败");
        }
    }

    /// 删除缓存键
    pub async fn del(&self, key: &str) {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis del: 获取连接失败");
                return;
            }
        };
        if let Err(e) = redis::cmd("DEL")
            .arg(key)
            .query_async::<i32>(&mut conn)
            .await
        {
            tracing::warn!(key, error = %e, "Redis del: 删除失败");
        }
    }

    /// 按前缀批量删除缓存键
    pub async fn del_by_prefix(&self, prefix: &str) {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(prefix, error = %e, "Redis del_by_prefix: 获取连接失败");
                return;
            }
        };
        // 使用 SCAN 避免阻塞 Redis
        let pattern = format!("{}*", prefix);
        let mut cursor: u64 = 0;
        loop {
            let (new_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(100)
                .query_async(&mut conn)
                .await
                .unwrap_or((0, vec![]));

            if !keys.is_empty() {
                let _: Result<(), _> = redis::cmd("DEL")
                    .arg(&keys)
                    .query_async(&mut conn)
                    .await;
            }

            cursor = new_cursor;
            if cursor == 0 {
                break;
            }
        }
    }

    // ── 原子计数器（配额管理） ──

    /// 原子递增计数器，返回递增后的值。如果 key 不存在则初始化为 incr_value
    pub async fn incr(&self, key: &str, incr_value: i64, ttl_secs: Option<u64>) -> Option<i64> {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis incr: 获取连接失败");
                return None;
            }
        };
        // 使用 Lua 脚本保证 INCRBY + EXPIRE 原子性
        let lua = r#"
            local val = redis.call('INCRBY', KEYS[1], ARGV[1])
            if ARGV[2] and tonumber(ARGV[2]) > 0 then
                redis.call('EXPIRE', KEYS[1], ARGV[2])
            end
            return val
        "#;
        let result: i64 = redis::cmd("EVAL")
            .arg(lua)
            .arg(1)
            .arg(key)
            .arg(incr_value)
            .arg(ttl_secs.unwrap_or(0))
            .query_async(&mut conn)
            .await
            .ok()?;

        Some(result)
    }

    /// 获取计数器当前值
    pub async fn get_counter(&self, key: &str) -> Option<i64> {
        let mut conn = self.conn().await.ok()?;
        let val: Option<i64> = redis::cmd("GET")
            .arg(key)
            .query_async(&mut conn)
            .await
            .ok()
            .flatten();
        val
    }

    // ── 滑动窗口限速（Redis 实现） ──

    /// 滑动窗口限速检查
    /// 返回 (allowed: bool, current_count: u32)
    pub async fn sliding_window_check(&self, key: &str, max_requests: u32, window_secs: u64) -> (bool, u32) {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(key, error = %e, "Redis sliding_window: 获取连接失败，放行请求");
                return (true, 0);
            }
        };

        let now_ms = chrono::Utc::now().timestamp_millis();
        let window_start_ms = now_ms - (window_secs as i64 * 1000);

        let lua = r#"
            -- 移除窗口外的记录
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[1])
            -- 获取当前窗口计数
            local count = redis.call('ZCARD', KEYS[1])
            -- 判断是否允许
            if tonumber(count) < tonumber(ARGV[2]) then
                -- 添加新记录
                redis.call('ZADD', KEYS[1], ARGV[3], ARGV[3] .. ':' .. math.random(1, 1000000))
                -- 设置过期时间（窗口的 2 倍，防止残留）
                redis.call('EXPIRE', KEYS[1], ARGV[4])
                return {1, count + 1}
            else
                return {0, count}
            end
        "#;

        let result: (i64, i64) = redis::cmd("EVAL")
            .arg(lua)
            .arg(1)
            .arg(key)
            .arg(window_start_ms)
            .arg(max_requests)
            .arg(now_ms)
            .arg(window_secs * 2)
            .query_async(&mut conn)
            .await
            .unwrap_or((1, 0)); // Redis 不可用时放行

        (result.0 == 1, result.1 as u32)
    }

    // ── Key 命名空间 ──

    /// User Key 认证缓存 key: `uk:{key_hash}`
    pub fn user_key_cache_key(key_hash: &str) -> String {
        format!("uk:{}", key_hash)
    }

    /// User Key 配额日计数 key: `quota:{key_id}:d:{date}`
    pub fn quota_daily_key(key_id: &str, date: &str) -> String {
        format!("quota:{}:d:{}", key_id, date)
    }

    /// User Key 配额月计数 key: `quota:{key_id}:m:{year_month}`
    pub fn quota_monthly_key(key_id: &str, year_month: &str) -> String {
        format!("quota:{}:m:{}", key_id, year_month)
    }

    /// Provider Key 缓存 key: `pk:{provider}`
    pub fn provider_key_cache_key(provider: &str) -> String {
        format!("pk:{}", provider)
    }

    /// Rate limiter key: `rl:{client_id}`
    pub fn rate_limit_key(client_id: &str) -> String {
        format!("rl:{}", client_id)
    }

    /// Admin 统计快照 key: `stats:{key_id}`
    pub fn stats_snapshot_key(key_id: &str) -> String {
        format!("stats:{}", key_id)
    }
}
