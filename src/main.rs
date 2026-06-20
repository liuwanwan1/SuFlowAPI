mod config;
mod crypto;
mod handlers;
mod health_check;
mod key_pool;
mod middleware;
mod models;
mod provider_registry;
mod proxy;
mod rate_limiter;
mod redis;
mod usage_tracker;
mod user_key;

use actix_cors::Cors;
use actix_web::{web, App, HttpServer, HttpRequest, HttpResponse, middleware as actix_middleware, middleware::DefaultHeaders, dev::Service, HttpMessage};
use chrono::Datelike;
use actix_files::NamedFile;
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};
use tokio::signal;
use std::sync::Arc;

use crate::config::AppConfig;
use crate::key_pool::KeyPool;
use crate::middleware::check_admin;
use crate::models::ErrorResponse;
use crate::proxy::build_http_client;
use crate::rate_limiter::RateLimiter;
use crate::redis::RedisCache;
use crate::usage_tracker::UsageTracker;
use crate::user_key::UserKeyPool;

#[actix_web::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(true))
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = AppConfig::from_env()?;
    let bind_addr = config.bind_addr();
    let workers = config.server_workers;

    let db = PgPoolOptions::new()
        .max_connections(config.db_max_connections)
        .connect(&config.database_url)
        .await?;
    tracing::info!("Connected to PostgreSQL");

    sqlx::migrate!("./migrations").run(&db).await?;

    ensure_partitions(&db).await?;

    // 初始化 Redis 连接池（可选，连接失败时降级为纯内存模式）
    let redis_cache = match RedisCache::new(&config.redis_url) {
        Ok(cache) => {
            // 验证连接
            match cache.conn().await {
                Ok(_) => {
                    tracing::info!("Connected to Redis at {}", config.redis_url);
                    Some(cache)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Redis 连接失败，降级为纯内存缓存模式");
                    None
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "Redis 初始化失败，降级为纯内存缓存模式");
            None
        }
    };

    let key_pool = KeyPool::new(db.clone(), config.clone(), redis_cache.clone());
    let user_key_pool = UserKeyPool::new(db.clone(), redis_cache.clone());
    let usage_tracker = UsageTracker::new(db.clone(), redis_cache.clone());
    let rate_limiter = RateLimiter::new(120, redis_cache.clone());
    let http_client = build_http_client(&config);

    // 启动时预加载 Key 缓存
    if let Err(e) = key_pool.refresh_cache().await {
        tracing::warn!(error = %e, "启动时预加载 Key 缓存失败");
    }

    // 启动 Provider Key 健康检查（每 5 分钟探测一次）
    health_check::start_health_check(
        Arc::new(key_pool.clone()),
        http_client.clone(),
        300,
    );

    // 启动每小时聚合任务
    let agg_tracker = usage_tracker.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3600));
        ticker.tick().await; // 首次跳过，等待第一个完整小时
        loop {
            ticker.tick().await;
            if let Err(e) = agg_tracker.aggregate_hourly().await {
                tracing::error!(error = %e, "Hourly aggregation failed");
            }
        }
    });

    // 启动定时异常检测任务（每 60 秒对所有活跃 Key 执行一次）
    let anomaly_tracker = usage_tracker.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        ticker.tick().await; // 首次跳过
        loop {
            ticker.tick().await;
            if let Err(e) = anomaly_tracker.detect_anomalies_batch().await {
                tracing::error!(error = %e, "Anomaly detection batch failed");
            }
        }
    });

    // 启动 RateLimiter 定时清理任务（每 5 分钟清理过期窗口）
    let cleanup_limiter = rate_limiter.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            cleanup_limiter.cleanup();
        }
    });

    let cors_origins = config.cors_allowed_origins.clone();

    tracing::info!(addr = %bind_addr, workers, "SuFlow API server starting");

    // 注册信号处理，用于优雅关闭
    let handle = tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("Shutdown signal received, stopping server...");
    });

    let server = HttpServer::new(move || {
        let cors = if cors_origins.is_empty() {
            // 未配置 CORS origins 时不允许跨域，仅同源访问
            Cors::default()
                .max_age(3600)
        } else {
            let mut c = Cors::default()
                .allow_any_method()
                .allow_any_header()
                .max_age(3600);
            for origin in cors_origins.split(',') {
                let origin = origin.trim();
                if !origin.is_empty() {
                    c = c.allowed_origin(origin);
                }
            }
            c
        };
        App::new()
            .wrap(cors)
            .wrap(DefaultHeaders::new()
                .add(("X-Content-Type-Options", "nosniff"))
                .add(("X-Frame-Options", "DENY"))
                .add(("X-XSS-Protection", "1; mode=block"))
                .add(("Referrer-Policy", "strict-origin-when-cross-origin"))
                // TODO: admin.html 使用内联脚本和样式，暂时保留 'unsafe-inline'。
                // 后续计划：迁移到 nonce 方案（生成随机 nonce，CSP 使用 nonce-<random>，
                // 在响应中为 script/style 标签添加 nonce 属性），彻底移除 'unsafe-inline'。
                .add(("Content-Security-Policy", "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self'"))
            )
            // X-Request-ID 中间件：为每个请求生成/传递唯一 ID
            .wrap_fn(|req, srv| {
                let request_id = req.headers()
                    .get("X-Request-ID")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                req.extensions_mut().insert(crate::middleware::RequestId(request_id.clone()));
                let fut = srv.call(req);
                async move {
                    let mut res = fut.await?;
                    res.headers_mut().insert(
                        actix_web::http::header::HeaderName::from_static("x-request-id"),
                        actix_web::http::header::HeaderValue::from_str(&request_id)
                            .unwrap_or_else(|_| actix_web::http::header::HeaderValue::from_static("unknown")),
                    );
                    Ok(res)
                }
            })
            .wrap(actix_middleware::Logger::new("%a \"%r\" %s %b \"%{Referer}i\" \"%{User-Agent}i\" %Dms"))
            .app_data(web::JsonConfig::default().limit(10 * 1024 * 1024)) // 10MB 请求体大小限制
            .app_data(web::Data::new(key_pool.clone()))
            .app_data(web::Data::new(user_key_pool.clone()))
            .app_data(web::Data::new(config.clone()))
            .app_data(web::Data::new(rate_limiter.clone()))
            .app_data(web::Data::new(usage_tracker.clone()))
            .app_data(web::Data::new(http_client.clone()))
            .route("/v1/chat/completions", web::post().to(handlers::chat::chat_completions))
            // 带版本号的 Admin API 路由（推荐）
            .route("/api/v1/admin/keys", web::get().to(handlers::admin::list_keys))
            .route("/api/v1/admin/keys", web::post().to(handlers::admin::add_key))
            .route("/api/v1/admin/keys/{id}", web::patch().to(handlers::admin::update_key))
            .route("/api/v1/admin/keys/{id}", web::delete().to(handlers::admin::delete_key))
            .route("/api/v1/admin/user-keys", web::get().to(handlers::user_key::list_user_keys))
            .route("/api/v1/admin/user-keys", web::post().to(handlers::user_key::create_user_key))
            .route("/api/v1/admin/user-keys/{id}", web::patch().to(handlers::user_key::update_user_key))
            .route("/api/v1/admin/user-keys/{id}", web::delete().to(handlers::user_key::delete_user_key))
            .route("/api/v1/admin/usage", web::get().to(handlers::usage::usage_report))
            .route("/api/v1/admin/usage/{key_id}", web::get().to(handlers::usage::key_usage))
            .route("/api/v1/admin/usage/{key_id}/records", web::get().to(handlers::usage::key_records))
            .route("/api/v1/admin/alerts", web::get().to(handlers::usage::active_alerts))
            .route("/api/v1/admin/alerts/{key_id}", web::get().to(handlers::usage::key_alerts))
            .route("/api/v1/admin/alerts/{key_id}/{idx}", web::post().to(handlers::usage::ack_alert))
            .route("/api/v1/admin/health", web::get().to(handlers::admin::health))
            .route("/api/v1/admin/encryption", web::get().to(handlers::admin::encryption_status))
            .route("/api/v1/admin/encryption/migrate", web::post().to(handlers::admin::migrate_encryption))
            // 旧版 Admin API 路由（向后兼容）
            .route("/admin/keys", web::get().to(handlers::admin::list_keys))
            .route("/admin/keys", web::post().to(handlers::admin::add_key))
            .route("/admin/keys/{id}", web::patch().to(handlers::admin::update_key))
            .route("/admin/keys/{id}", web::delete().to(handlers::admin::delete_key))
            .route("/admin/user-keys", web::get().to(handlers::user_key::list_user_keys))
            .route("/admin/user-keys", web::post().to(handlers::user_key::create_user_key))
            .route("/admin/user-keys/{id}", web::patch().to(handlers::user_key::update_user_key))
            .route("/admin/user-keys/{id}", web::delete().to(handlers::user_key::delete_user_key))
            .route("/admin/usage", web::get().to(handlers::usage::usage_report))
            .route("/admin/usage/{key_id}", web::get().to(handlers::usage::key_usage))
            .route("/admin/usage/{key_id}/records", web::get().to(handlers::usage::key_records))
            .route("/admin/alerts", web::get().to(handlers::usage::active_alerts))
            .route("/admin/alerts/{key_id}", web::get().to(handlers::usage::key_alerts))
            .route("/admin/alerts/{key_id}/{idx}", web::post().to(handlers::usage::ack_alert))
            .route("/admin/health", web::get().to(handlers::admin::health))
            .route("/admin/encryption", web::get().to(handlers::admin::encryption_status))
            .route("/admin/encryption/migrate", web::post().to(handlers::admin::migrate_encryption))
            .route("/health", web::get().to(|| async { "OK" }))
            .route("/metrics", web::get().to(metrics_handler))
            .route("/admin", web::get().to(serve_admin_ui))
            .route("/", web::get().to(|| async {
                actix_web::HttpResponse::Found()
                    .append_header(("Location", "/admin"))
                    .finish()
            }))
    })
    .workers(workers)
    .bind(&bind_addr)?
    .shutdown_timeout(30)
    .run();

    // 等待服务器或信号
    tokio::select! {
        result = server => {
            if let Err(e) = result {
                tracing::error!(error = %e, "Server error");
            }
        }
        _ = handle => {
            tracing::info!("Graceful shutdown initiated");
        }
    }

    Ok(())
}

/// 简单的 Prometheus 风格 metrics 端点
async fn metrics_handler(
    req: HttpRequest,
    pool: web::Data<KeyPool>,
    user_key_pool: web::Data<UserKeyPool>,
    rate_limiter: web::Data<RateLimiter>,
    config: web::Data<AppConfig>,
) -> Result<HttpResponse, ErrorResponse> {
    // /metrics 端点需要 Admin 认证，防止系统规模信息泄露
    check_admin(&req, &config)?;
    let pk_status = pool.status().await.unwrap_or_else(|_| crate::models::PoolStatus {
        total_keys: 0, active_keys: 0, keys: vec![],
    });
    let uk_list = user_key_pool.list_keys().await.unwrap_or_default();

    let active_provider_keys = pk_status.active_keys;
    let total_provider_keys = pk_status.total_keys;
    let active_user_keys = uk_list.iter().filter(|k| k.enabled).count();
    let total_user_keys = uk_list.len();

    // 计算 RPM（从 rate_limiter 的当前窗口统计）
    let rpm = rate_limiter.current_total_rpm();

    let body = format!(
        "# HELP suflow_provider_keys_total Total number of provider keys\n# TYPE suflow_provider_keys_total gauge\nsuflow_provider_keys_total {}\n\
         # HELP suflow_provider_keys_active Active provider keys\n# TYPE suflow_provider_keys_active gauge\nsuflow_provider_keys_active {}\n\
         # HELP suflow_user_keys_total Total number of user keys\n# TYPE suflow_user_keys_total gauge\nsuflow_user_keys_total {}\n\
         # HELP suflow_user_keys_active Active user keys\n# TYPE suflow_user_keys_active gauge\nsuflow_user_keys_active {}\n\
         # HELP suflow_rpm_current Current requests per minute\n# TYPE suflow_rpm_current gauge\nsuflow_rpm_current {}\n",
        total_provider_keys, active_provider_keys, total_user_keys, active_user_keys, rpm
    );

    Ok(actix_web::HttpResponse::Ok()
        .content_type("text/plain; version=0.0.4; charset=utf-8")
        .body(body))
}

async fn serve_admin_ui() -> actix_web::Result<NamedFile> {
    // 优先从可执行文件同级目录查找，再从当前工作目录查找
    let paths = [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("admin.html")))
            .unwrap_or_default(),
        std::path::PathBuf::from("admin.html"),
    ];
    for p in &paths {
        if p.exists() {
            return Ok(NamedFile::open(p)?);
        }
    }
    Err(actix_web::error::ErrorNotFound("admin.html not found"))
}

/// 监听 SIGTERM/SIGINT 信号，触发优雅关闭
async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Ctrl+C received, shutting down gracefully..."),
        _ = terminate => tracing::info!("SIGTERM received, shutting down gracefully..."),
    }
}

/// 确保当前月和未来 3 个月的 usage_records 分区存在
async fn ensure_partitions(db: &sqlx::PgPool) -> anyhow::Result<()> {
    let now = chrono::Utc::now();
    for offset in 0..4 {
        let date = now + chrono::Duration::days(offset as i64 * 30);
        let year = date.year();
        let month = date.month();
        let partition_name = format!("usage_records_{}_{}", year, format!("{:02}", month));

        // 安全校验：分区名只允许字母数字下划线
        if !partition_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            anyhow::bail!("Invalid partition name: {}", partition_name);
        }

        let start = format!("{}-{:02}-01", year, month);
        // 下一个月
        let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
        let end = format!("{}-{:02}-01", next_year, next_month);

        let query = format!(
            "CREATE TABLE IF NOT EXISTS {} PARTITION OF usage_records FOR VALUES FROM ('{}') TO ('{}')",
            partition_name, start, end
        );
        sqlx::query(&query).execute(db).await?;
        tracing::info!(partition = %partition_name, "Partition ensured");
    }
    Ok(())
}
