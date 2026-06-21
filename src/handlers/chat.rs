use crate::config::AppConfig;
use crate::key_pool::KeyPool;
use crate::models::{ChatRequest, ErrorResponse, mask_key};
use crate::proxy;
use crate::rate_limiter::RateLimiter;
use crate::usage_tracker::UsageTracker;
use crate::user_key::UserKeyPool;
use actix_web::{web, HttpRequest, HttpResponse};
use reqwest::Client;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};

pub async fn chat_completions(
    req: HttpRequest,
    pool: web::Data<KeyPool>,
    user_key_pool: web::Data<UserKeyPool>,
    _config: web::Data<AppConfig>,
    rate_limiter: web::Data<RateLimiter>,
    usage_tracker: web::Data<UsageTracker>,
    http_client: web::Data<Client>,
    body: web::Json<ChatRequest>,
) -> Result<HttpResponse, ErrorResponse> {
    let chat_req = body.into_inner();
    let t0 = Instant::now();

    let user_key_str = extract_bearer(&req).ok_or_else(|| {
        ErrorResponse::new("Missing Authorization header. Use: Bearer <your-key>", "auth_error")
    })?;

    let user_key = user_key_pool.authenticate(&user_key_str).await.ok_or_else(|| {
        warn!(key_prefix = %mask_key(&user_key_str), "Invalid or disabled user key");
        ErrorResponse::new("Invalid API key", "auth_error")
    })?;

    if !rate_limiter.check(&user_key.id).await {
        return Err(ErrorResponse::with_code("Too many requests.", "rate_limit", "rpm_exceeded"));
    }

    // IP 级别限速检查
    let client_ip = req.connection_info()
        .peer_addr()
        .unwrap_or("unknown")
        .to_string();
    if !rate_limiter.check_ip(&client_ip).await {
        return Err(ErrorResponse::with_code("Too many requests from your IP.", "rate_limit", "ip_rate_exceeded"));
    }

    let provider = chat_req.provider.clone().unwrap_or_else(|| "openai".to_string());
    if !user_key_pool.can_use_provider(&user_key, &provider) {
        // 不暴露具体 provider 名称
        return Err(ErrorResponse::new("Requested provider not allowed for this key", "provider_denied"));
    }

    let estimated_tokens = proxy::estimate_tokens(&chat_req);
    let reserved_tokens = estimated_tokens.min(i32::MAX as u32) as i32;
    let quota = user_key_pool.check_quota(&user_key.id, estimated_tokens).await.map_err(|e| {
        ErrorResponse::from_db(e, "check_quota")
    })?;
    if !quota.allowed {
        return Err(ErrorResponse::with_code(
            format!("Quota exceeded. Daily: {} remaining, Monthly: {} remaining", quota.daily_remaining, quota.monthly_remaining),
            "quota_exceeded", "insufficient_quota",
        ));
    }

    let (provider_key_id, provider_key, base_url_override) = match pool.select_key(&provider).await {
        Some(selected) => selected,
        None => {
            user_key_pool.incr_quota_usage(&user_key.id, -reserved_tokens).await;
            // 不暴露具体 provider 名称，防止攻击者枚举已配置的 Provider
            return Err(ErrorResponse::new("No available keys for the requested provider", "no_keys"));
        }
    };

    info!(user_key_id = %user_key.id, provider_key_id = %provider_key_id, provider, model = %chat_req.model, stream = chat_req.stream, "Chat request");

    if chat_req.stream {
        // 流完成标志，用于后台补录任务精确等待
        let stream_done = Arc::new(AtomicBool::new(false));
        let stream_done_clone = stream_done.clone();

        let (byte_stream, usage_holder) = match proxy::proxy_chat_stream(&http_client, &chat_req, &provider_key, base_url_override, Some(stream_done)).await {
            Ok(result) => result,
            Err(e) => {
                user_key_pool.incr_quota_usage(&user_key.id, -reserved_tokens).await;
                pool.release_key(&provider_key_id);
                return Err(e);
            }
        };

        // 流式场景：先记录估算用量（仅 prompt_tokens），流结束后异步更新为实际用量
        let estimated_usage = usage_holder.lock().await.clone();
        // 初始仅记录 prompt_tokens，不包含 max_completion，避免多扣
        let initial_tokens = estimated_usage.prompt_tokens.max(1);
        let elapsed = t0.elapsed();
        let _ = usage_tracker.record(&user_key.id, true, &user_key.label, &provider, &chat_req.model, initial_tokens as i32, elapsed.as_millis() as i64, false, None).await;
        let _ = usage_tracker.record(&provider_key_id, false, "", &provider, &chat_req.model, initial_tokens as i32, elapsed.as_millis() as i64, false, None).await;

        // 启动后台任务，轮询等待流完成后用实际 usage 补录差额（可正可负）
        let tracker = usage_tracker.into_inner();
        let quota_pool = user_key_pool.into_inner();
        let user_key_id = user_key.id.clone();
        let user_key_label = user_key.label.clone();
        let model = chat_req.model.clone();
        let initial_recorded = initial_tokens;
        let quota_reserved = reserved_tokens as i64;
        tokio::spawn(async move {
            // 轮询等待流完成，最多 300 秒（600 次 × 500ms）
            for _ in 0..600 {
                if stream_done_clone.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            let final_usage = usage_holder.lock().await.clone();
            // 差值可正可负：实际用量 > 估算则补扣，实际用量 < 估算则退还
            let diff = final_usage.total_tokens as i64 - initial_recorded as i64;
            let quota_diff = final_usage.total_tokens as i64 - quota_reserved;
            if diff != 0 {
                if let Err(e) = tracker.record(&user_key_id, true, &user_key_label, &provider, &model, diff as i32, 0, false, None).await {
                    warn!(error = %e, user_key_id = %user_key_id, "流式用量补录失败");
                }
                if let Err(e) = tracker.record(&provider_key_id, false, "", &provider, &model, diff as i32, 0, false, None).await {
                    warn!(error = %e, provider_key_id = %provider_key_id, "流式用量补录失败");
                }
            }
            if quota_diff != 0 {
                let quota_adjust = quota_diff.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                quota_pool.incr_quota_usage(&user_key_id, quota_adjust).await;
            }
        });

        Ok(HttpResponse::Ok().content_type("text/event-stream").insert_header(("Cache-Control", "no-cache")).insert_header(("Connection", "keep-alive")).streaming(byte_stream))
    } else {
        let (response_body, usage) = match proxy::proxy_chat(&http_client, &chat_req, &provider_key, base_url_override).await {
            Ok(result) => result,
            Err(e) => {
                user_key_pool.incr_quota_usage(&user_key.id, -reserved_tokens).await;
                pool.release_key(&provider_key_id);
                return Err(e);
            }
        };
        let actual_tokens = usage.total_tokens.max(estimated_tokens);
        let elapsed = t0.elapsed();
        let _ = usage_tracker.record(&user_key.id, true, &user_key.label, &provider, &chat_req.model, actual_tokens as i32, elapsed.as_millis() as i64, false, None).await;
        let _ = usage_tracker.record(&provider_key_id, false, "", &provider, &chat_req.model, actual_tokens as i32, elapsed.as_millis() as i64, false, None).await;
        Ok(HttpResponse::Ok().json(&response_body))
    }
}

fn extract_bearer(req: &HttpRequest) -> Option<String> {
    let header = req.headers().get("Authorization")?.to_str().ok()?;
    if header.len() < 8 || !header[..7].eq_ignore_ascii_case("Bearer ") { return None; }
    Some(header[7..].trim().to_string())
}
