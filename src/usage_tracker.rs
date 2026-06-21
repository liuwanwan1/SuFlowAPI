use crate::models::{AnomalyAlert, AnomalyRule, UsageRecord, UsageSnapshot, UsageReport};
use crate::redis::RedisCache;
use chrono::{Local, Utc};
use sqlx::PgPool;

/// Usage tracking backed by PostgreSQL + Redis cache.
#[derive(Clone)]
pub struct UsageTracker {
    db: PgPool,
    redis: Option<RedisCache>,
}

impl UsageTracker {
    pub fn new(db: PgPool, redis: Option<RedisCache>) -> Self {
        Self { db, redis }
    }

    /// Record a single request. Called after every chat completion.
    pub async fn record(
        &self,
        key_id: &str,
        is_user_key: bool,
        key_label: &str,
        provider: &str,
        model: &str,
        tokens: i32,
        latency_ms: i64,
        is_error: bool,
        error_msg: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO usage_records (key_id, is_user_key, key_label, provider, model, tokens, latency_ms, is_error, error_msg)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
        )
        .bind(key_id).bind(is_user_key).bind(key_label).bind(provider).bind(model)
        .bind(tokens).bind(latency_ms).bind(is_error).bind(error_msg)
        .execute(&self.db).await?;

        // 异常检测已改为定时批量执行，不再每次请求触发

        Ok(())
    }

    /// 对所有活跃 Key 执行异常检测（定时调用）
    pub async fn detect_anomalies_batch(&self) -> Result<(), sqlx::Error> {
        let key_ids: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT key_id FROM usage_records WHERE timestamp > now() - INTERVAL '1 hour'"
        ).fetch_all(&self.db).await?;

        for (kid,) in key_ids {
            if let Err(e) = detect_anomalies(&self.db, &kid).await {
                tracing::warn!(key_id = %kid, error = %e, "异常检测失败");
            }
        }

        Ok(())
    }

    /// Get usage snapshot for a single key (with Redis cache).
    pub async fn snapshot(&self, key_id: &str) -> Result<Option<UsageSnapshot>, sqlx::Error> {
        // 尝试从 Redis 缓存读取（TTL 30 秒）
        if let Some(ref redis) = self.redis {
            let cache_key = RedisCache::stats_snapshot_key(key_id);
            if let Some(cached) = redis.get::<UsageSnapshot>(&cache_key).await {
                return Ok(Some(cached));
            }
        }

        // 缓存未命中，查 DB
        let result = self.snapshot_from_db(key_id).await?;

        // 回填 Redis 缓存
        if let (Some(ref redis), Some(ref snap)) = (&self.redis, &result) {
            let cache_key = RedisCache::stats_snapshot_key(key_id);
            redis.set(&cache_key, snap, 30).await;
        }

        Ok(result)
    }

    /// 从 DB 查询 usage snapshot
    async fn snapshot_from_db(&self, key_id: &str) -> Result<Option<UsageSnapshot>, sqlx::Error> {
        // 限制查询范围为近 30 天，避免全表扫描
        let total: Option<(i64, i64)> = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '30 days'"
        ).bind(key_id).fetch_optional(&self.db).await?.map(|r: (i64, i64)| r);

        let (total_requests, total_tokens) = total.unwrap_or((0, 0));
        if total_requests == 0 { return Ok(None); }

        let rpm_current: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '1 minute'"
        ).bind(key_id).fetch_one(&self.db).await?;
        let rpm_5min: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '5 minutes'"
        ).bind(key_id).fetch_one(&self.db).await?;
        let rpm_1h: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '1 hour'"
        ).bind(key_id).fetch_one(&self.db).await?;
        let today_start = Local::now().date_naive();
        let today_tokens: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1 AND timestamp >= $2"
        ).bind(key_id).bind(today_start).fetch_one(&self.db).await?;
        let errors: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND is_error = true AND timestamp > now() - INTERVAL '30 days'"
        ).bind(key_id).fetch_one(&self.db).await?;
        let avg_latency: Option<(f64,)> = sqlx::query_as(
            "SELECT AVG(latency_ms) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '30 days'"
        ).bind(key_id).fetch_optional(&self.db).await?.map(|r: (f64,)| r);

        Ok(Some(UsageSnapshot {
            key_id: key_id.to_string(),
            rpm_current: rpm_current.0 as u32,
            rpm_5min_avg: (rpm_5min.0 as f64 / 5.0).round() as u32,
            rpm_1h_avg: (rpm_1h.0 as f64 / 60.0).round() as u32,
            tokens_today: today_tokens.0 as u64,
            total_requests: total_requests as usize,
            total_tokens: total_tokens as u64,
            error_rate: if total_requests > 0 { errors.0 as f64 / total_requests as f64 } else { 0.0 },
            avg_latency_ms: avg_latency.map(|r| r.0.round() as u64).unwrap_or(0),
            recent_requests: rpm_1h.0 as u32,
        }))
    }

    /// Get all snapshots with is_user_key flag (批量查询，避免 N+1).
    async fn all_snapshots_with_flag(&self) -> Result<Vec<(UsageSnapshot, bool)>, sqlx::Error> {
        // 单次 SQL 查询获取所有活跃 Key 的统计数据（含 is_user_key 标志）
        let rows = sqlx::query_as::<_, (String, bool, i64, i64, i64, i64, i64, i64, Option<f64>)>(
            "SELECT
                key_id,
                bool_or(is_user_key) AS is_user_key,
                COALESCE(SUM(CASE WHEN timestamp > now() - INTERVAL '30 days' THEN 1 ELSE 0 END), 0) AS total_requests,
                COALESCE(SUM(CASE WHEN timestamp > now() - INTERVAL '30 days' THEN tokens ELSE 0 END), 0) AS total_tokens,
                COALESCE(COUNT(CASE WHEN timestamp > now() - INTERVAL '1 minute' THEN 1 END), 0) AS rpm_current,
                COALESCE(COUNT(CASE WHEN timestamp > now() - INTERVAL '5 minutes' THEN 1 END), 0) AS rpm_5min,
                COALESCE(COUNT(CASE WHEN timestamp > now() - INTERVAL '1 hour' THEN 1 END), 0) AS rpm_1h,
                COALESCE(SUM(CASE WHEN timestamp >= date_trunc('day', now()) THEN tokens ELSE 0 END), 0) AS tokens_today,
                AVG(CASE WHEN timestamp > now() - INTERVAL '30 days' THEN latency_ms END) AS avg_latency
             FROM usage_records
             WHERE timestamp > now() - INTERVAL '30 days'
             GROUP BY key_id"
        ).fetch_all(&self.db).await?;

        // 查询错误率
        let error_rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT key_id, COUNT(*) AS error_count
             FROM usage_records
             WHERE is_error = true AND timestamp > now() - INTERVAL '30 days'
             GROUP BY key_id"
        ).fetch_all(&self.db).await?;

        let error_map: std::collections::HashMap<String, i64> = error_rows.into_iter().collect();

        let snapshots = rows.into_iter().map(|r| {
            let errors = error_map.get(&r.0).copied().unwrap_or(0);
            let is_user_key = r.1;
            let snapshot = UsageSnapshot {
                key_id: r.0,
                rpm_current: r.4 as u32,
                rpm_5min_avg: (r.5 as f64 / 5.0).round() as u32,
                rpm_1h_avg: (r.6 as f64 / 60.0).round() as u32,
                tokens_today: r.7 as u64,
                total_requests: r.2 as usize,
                total_tokens: r.3 as u64,
                error_rate: if r.2 > 0 { errors as f64 / r.2 as f64 } else { 0.0 },
                avg_latency_ms: r.8.map(|v| v.round() as u64).unwrap_or(0),
                recent_requests: r.6 as u32,
            };
            (snapshot, is_user_key)
        }).collect();

        Ok(snapshots)
    }

    /// Get usage report (provider + user keys split).
    pub async fn usage_report(&self) -> Result<UsageReport, sqlx::Error> {
        let snapshots = self.all_snapshots_with_flag().await?;
        let today_total: (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(tokens),0) FROM usage_records WHERE timestamp >= $1"
        ).bind(Local::now().date_naive()).fetch_one(&self.db).await?;
        let today_req: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM usage_records WHERE timestamp >= $1"
        ).bind(Local::now().date_naive()).fetch_one(&self.db).await?;

        // 使用 is_user_key 字段分区，而非 key_id 长度
        let (provider_keys, user_keys): (Vec<_>, Vec<_>) =
            snapshots.into_iter().partition(|(_, is_user_key)| !is_user_key);
        Ok(UsageReport {
            provider_keys: provider_keys.into_iter().map(|(s, _)| s).collect(),
            user_keys: user_keys.into_iter().map(|(s, _)| s).collect(),
            total_requests_today: today_req.0 as u64,
            total_tokens_today: today_total.0 as u64,
        })
    }

    /// Recent records for a key.
    pub async fn recent_records(&self, key_id: &str, limit: i64) -> Result<Vec<UsageRecord>, sqlx::Error> {
        let rows = sqlx::query_as::<_, UsageRecordRow>(
            "SELECT timestamp, key_id, is_user_key, key_label, provider, model, tokens, latency_ms, is_error, error_msg
             FROM usage_records WHERE key_id = $1 ORDER BY timestamp DESC LIMIT $2"
        ).bind(key_id).bind(limit).fetch_all(&self.db).await?;
        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    // ── Alerts ──

    pub async fn active_alerts(&self) -> Result<Vec<AnomalyAlert>, sqlx::Error> {
        let rows = sqlx::query_as::<_, AlertRow>(
            "SELECT id, key_id, rule, severity, message, detected_at, acknowledged FROM anomaly_alerts WHERE acknowledged = false ORDER BY detected_at DESC"
        ).fetch_all(&self.db).await?;
        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    pub async fn key_alerts(&self, key_id: &str) -> Result<Vec<AnomalyAlert>, sqlx::Error> {
        let rows = sqlx::query_as::<_, AlertRow>(
            "SELECT id, key_id, rule, severity, message, detected_at, acknowledged FROM anomaly_alerts WHERE key_id = $1 ORDER BY detected_at DESC"
        ).bind(key_id).fetch_all(&self.db).await?;
        Ok(rows.into_iter().map(|r| r.into()).collect())
    }

    pub async fn acknowledge_alert(&self, key_id: &str, idx: i64) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "UPDATE anomaly_alerts SET acknowledged = true WHERE key_id = $1 AND id = $2 AND acknowledged = false"
        ).bind(key_id).bind(idx).execute(&self.db).await?;
        Ok(rows.rows_affected() > 0)
    }

    pub async fn clear_alerts(&self, key_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE anomaly_alerts SET acknowledged = true WHERE key_id = $1").bind(key_id).execute(&self.db).await?;
        Ok(())
    }

    /// 将 usage_records 聚合写入 key_usage_hourly 表（每小时执行一次）
    pub async fn aggregate_hourly(&self) -> Result<u64, sqlx::Error> {
        // 聚合上一小时的记录到 key_usage_hourly
        let result = sqlx::query(
            "INSERT INTO key_usage_hourly (key_id, hour, is_user_key, provider, model, request_count, total_tokens, error_count, avg_latency_ms)
             SELECT
                 key_id,
                 date_trunc('hour', timestamp) AS hour,
                 bool_or(is_user_key) AS is_user_key,
                 max(provider) AS provider,
                 COALESCE(model, 'unknown'),
                 COUNT(*),
                 COALESCE(SUM(tokens), 0),
                 SUM(CASE WHEN is_error THEN 1 ELSE 0 END),
                 AVG(latency_ms)
             FROM usage_records
             WHERE timestamp >= date_trunc('hour', now() - INTERVAL '1 hour')
               AND timestamp < date_trunc('hour', now())
               AND NOT EXISTS (
                   SELECT 1 FROM key_usage_hourly h
                   WHERE h.key_id = usage_records.key_id
                     AND h.hour = date_trunc('hour', usage_records.timestamp)
                     AND h.model = COALESCE(usage_records.model, 'unknown')
               )
             GROUP BY key_id, date_trunc('hour', timestamp), model
             ON CONFLICT (key_id, hour, model)
             DO UPDATE SET
                 is_user_key = EXCLUDED.is_user_key,
                 provider = EXCLUDED.provider,
                 request_count = EXCLUDED.request_count,
                 total_tokens = EXCLUDED.total_tokens,
                 error_count = EXCLUDED.error_count,
                 avg_latency_ms = EXCLUDED.avg_latency_ms"
        ).execute(&self.db).await?;

        if result.rows_affected() > 0 {
            tracing::info!(rows_inserted = result.rows_affected(), "Hourly aggregation completed");
        }
        Ok(result.rows_affected())
    }
}

// ── Row types ──

#[derive(sqlx::FromRow)]
struct UsageRecordRow {
    timestamp: chrono::NaiveDateTime,
    key_id: String,
    is_user_key: bool,
    key_label: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    tokens: i32,
    latency_ms: i64,
    is_error: bool,
    error_msg: Option<String>,
}

impl From<UsageRecordRow> for UsageRecord {
    fn from(r: UsageRecordRow) -> Self {
        UsageRecord {
            timestamp: r.timestamp, key_id: r.key_id, is_user_key: r.is_user_key,
            key_label: r.key_label.unwrap_or_default(),
            provider: r.provider.unwrap_or_default(),
            model: r.model.unwrap_or_default(),
            tokens: r.tokens as u32, latency_ms: r.latency_ms as u64,
            is_error: r.is_error, error_msg: r.error_msg,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AlertRow {
    id: i64, key_id: String, rule: String, severity: String,
    message: String, detected_at: chrono::NaiveDateTime, acknowledged: bool,
}

impl From<AlertRow> for AnomalyAlert {
    fn from(r: AlertRow) -> Self {
        let rule = match r.rule.as_str() {
            "rpm_spike" => AnomalyRule::RpmSpike,
            "high_error_rate" => AnomalyRule::HighErrorRate,
            _ => AnomalyRule::LatencySpike,
        };
        AnomalyAlert { key_id: r.key_id, rule, severity: r.severity, message: r.message, detected_at: r.detected_at, acknowledged: r.acknowledged }
    }
}

// ── Anomaly Detection ──

async fn detect_anomalies(db: &PgPool, key_id: &str) -> Result<(), sqlx::Error> {
    let rpm_current: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '1 minute'"
    ).bind(key_id).fetch_one(db).await?;
    let rpm_5min: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '5 minutes'"
    ).bind(key_id).fetch_one(db).await?;
    // 限制查询范围为近 24 小时
    let total: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_error THEN 1 ELSE 0 END),0) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '24 hours'"
    ).bind(key_id).fetch_one(db).await?;
    let avg_latency: Option<(f64,)> = sqlx::query_as(
        "SELECT AVG(latency_ms) FROM usage_records WHERE key_id = $1 AND timestamp > now() - INTERVAL '24 hours'"
    ).bind(key_id).fetch_optional(db).await?.map(|r: (f64,)| r);

    let now = Utc::now().naive_utc();
    let total_requests = total.0;
    let error_count = total.1;

    // Rule 1: RPM spike
    if rpm_current.0 > 10 && rpm_5min.0 > 0 {
        let ratio = rpm_current.0 as f64 / (rpm_5min.0 as f64 / 5.0).max(1.0);
        if ratio > 3.0 {
            let _ = sqlx::query(
                "INSERT INTO anomaly_alerts (key_id, rule, severity, message, detected_at)
                 VALUES ($1, 'rpm_spike', $2, $3, $4)
                 ON CONFLICT (key_id, rule) WHERE acknowledged = false DO NOTHING"
            ).bind(key_id)
             .bind(if ratio > 10.0 { "critical" } else { "warning" })
             .bind(format!("RPM 异常飙升: 当前 {} req/min, 近5分钟均值 {} req/min ({}x)", rpm_current.0, rpm_5min.0 as f64 / 5.0, ratio as u32))
             .bind(now)
             .execute(db).await;
        }
    }

    // Rule 2: High error rate
    if total_requests >= 5 {
        let err_rate = error_count as f64 / total_requests as f64;
        if err_rate > 0.1 {
            let _ = sqlx::query(
                "INSERT INTO anomaly_alerts (key_id, rule, severity, message, detected_at)
                 VALUES ($1, 'high_error_rate', $2, $3, $4)
                 ON CONFLICT (key_id, rule) WHERE acknowledged = false DO NOTHING"
            ).bind(key_id)
             .bind(if err_rate > 0.3 { "critical" } else { "warning" })
             .bind(format!("错误率异常: {:.1}% ({}/{})", err_rate * 100.0, error_count, total_requests))
             .bind(now)
             .execute(db).await;
        }
    }

    // Rule 3: Latency spike
    if let Some((lat,)) = avg_latency {
        if lat > 5000.0 && total_requests >= 10 {
            let _ = sqlx::query(
                "INSERT INTO anomaly_alerts (key_id, rule, severity, message, detected_at)
                 VALUES ($1, 'latency_spike', 'warning', $2, $3)
                 ON CONFLICT (key_id, rule) WHERE acknowledged = false DO NOTHING"
            ).bind(key_id)
             .bind(format!("延迟异常: 平均 {:.0}ms，建议检查上游服务", lat))
             .bind(now)
             .execute(db).await;
        }
    }

    // Clean old alerts (> 7 days)
    let _ = sqlx::query("DELETE FROM anomaly_alerts WHERE detected_at < now() - INTERVAL '7 days'").execute(db).await;

    Ok(())
}
