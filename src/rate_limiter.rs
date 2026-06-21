use crate::redis::RedisCache;
use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Per-client rate limiter using a simple sliding window.
/// Separate from KeyPool — this limits by client ID and IP.
/// Redis 优先，本地 DashMap 回退。
#[derive(Clone)]
pub struct RateLimiter {
    windows: Arc<DashMap<String, ClientWindow>>,
    /// 客户端级别最大请求数
    max_requests: u32,
    /// IP 级别最大请求数
    ip_max_requests: u32,
    window_duration: Duration,
    /// Redis 滑动窗口限速（可选）
    redis: Option<RedisCache>,
}

struct ClientWindow {
    start: Instant,
    count: u32,
}

impl RateLimiter {
    pub fn new(max_requests_per_minute: u32, redis: Option<RedisCache>) -> Self {
        Self {
            windows: Arc::new(DashMap::new()),
            max_requests: max_requests_per_minute,
            ip_max_requests: 120, // IP 默认 120/min
            window_duration: Duration::from_secs(60),
            redis,
        }
    }

    /// Check if a client (identified by user key ID) is allowed to make a request.
    /// Returns true if allowed, false if rate limited.
    /// 优先使用 Redis 滑动窗口，回退到本地 DashMap。
    pub async fn check(&self, client_id: &str) -> bool {
        // 优先 Redis
        if let Some(ref redis) = self.redis {
            let key = RedisCache::rate_limit_key(client_id);
            if let Some((allowed, _)) = redis.sliding_window_check(&key, self.max_requests, 60).await {
                return allowed;
            }
        }

        // 回退：本地 DashMap
        let now = Instant::now();
        let mut window = self.windows.entry(client_id.to_string()).or_insert(ClientWindow {
            start: now,
            count: 0,
        });

        if now.duration_since(window.start) >= self.window_duration {
            window.start = now;
            window.count = 0;
        }

        if window.count >= self.max_requests {
            return false;
        }

        window.count += 1;
        true
    }

    /// 按 IP 地址限速，默认每分钟 120 次
    pub async fn check_ip(&self, ip: &str) -> bool {
        // 优先 Redis
        if let Some(ref redis) = self.redis {
            let key = format!("rl:ip:{}", ip);
            if let Some((allowed, _)) = redis.sliding_window_check(&key, self.ip_max_requests, 60).await {
                return allowed;
            }
        }

        // 回退：本地 DashMap
        let key = format!("ip:{}", ip);
        let now = Instant::now();
        let mut window = self.windows.entry(key).or_insert(ClientWindow {
            start: now,
            count: 0,
        });
        if now.duration_since(window.start) >= self.window_duration {
            window.start = now;
            window.count = 0;
        }
        if window.count >= self.ip_max_requests {
            return false;
        }
        window.count += 1;
        true
    }

    /// Remaining capacity in current window
    pub fn remaining(&self, client_id: &str) -> u32 {
        let now = Instant::now();
        if let Some(window) = self.windows.get(client_id) {
            if now.duration_since(window.start) < self.window_duration {
                return self.max_requests.saturating_sub(window.count);
            }
        }
        self.max_requests
    }

    /// 获取当前窗口内的总请求数（用于 metrics）
    pub fn current_total_rpm(&self) -> u32 {
        let now = Instant::now();
        self.windows.iter()
            .filter(|entry| {
                now.duration_since(entry.value().start) < self.window_duration
                    && !entry.key().starts_with("ip:")
            })
            .map(|entry| entry.value().count)
            .sum()
    }

    /// 清理过期的滑动窗口，防止内存泄漏
    pub fn cleanup(&self) {
        let now = Instant::now();
        self.windows.retain(|_, window| {
            now.duration_since(window.start) < self.window_duration
        });
    }
}
