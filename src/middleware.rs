use actix_web::HttpRequest;
use constant_time_eq::constant_time_eq;
use dashmap::DashMap;
use std::sync::LazyLock;
use crate::config::AppConfig;
use crate::models::ErrorResponse;

/// 基于 IP 的认证失败计数器：IP -> (失败次数, 锁定截止时间)
static AUTH_FAIL_MAP: LazyLock<DashMap<String, (u32, i64)>> = LazyLock::new(DashMap::new);

/// 最大连续失败次数，超过后锁定
const MAX_AUTH_FAILS: u32 = 5;
/// 锁定时长（秒）
const LOCKOUT_SECS: i64 = 60;

/// 校验 Admin API Key，所有管理接口共用
/// 使用常量时间比较防止时序攻击，并带有基于 IP 的暴力破解防护
pub fn check_admin(req: &HttpRequest, config: &AppConfig) -> Result<(), ErrorResponse> {
    // 获取客户端 IP
    let client_ip = req.connection_info()
        .peer_addr()
        .unwrap_or("unknown")
        .to_string();

    // 检查是否被锁定
    let now = chrono::Utc::now().timestamp();
    if let Some(entry) = AUTH_FAIL_MAP.get(&client_ip) {
        let (fail_count, locked_until) = entry.value();
        if *fail_count >= MAX_AUTH_FAILS && now < *locked_until {
            let remaining = locked_until - now;
            tracing::warn!(ip = %client_ip, remaining_secs = remaining, "Admin auth locked out");
            return Err(ErrorResponse::new(
                format!("Too many failed attempts. Try again in {} seconds.", remaining),
                "auth_locked",
            ));
        }
    }

    let auth = req.headers().get("Authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // 提取 Bearer 后的 token 部分，再用常量时间比较
    let token = auth.strip_prefix("Bearer ").unwrap_or("");
    if !token.is_empty() && constant_time_eq(token.as_bytes(), config.admin_api_key.as_bytes()) {
        // 认证成功，清除失败计数
        AUTH_FAIL_MAP.remove(&client_ip);
        Ok(())
    } else {
        // 认证失败，增加失败计数
        let mut should_lock = false;
        AUTH_FAIL_MAP.entry(client_ip.clone()).and_modify(|(count, locked_until)| {
            if *locked_until > 0 && now >= *locked_until {
                // 锁定已过期，重新计数
                *count = 1;
                *locked_until = 0;
            } else {
                *count += 1;
                if *count >= MAX_AUTH_FAILS {
                    *locked_until = now + LOCKOUT_SECS;
                    should_lock = true;
                }
            }
        }).or_insert((1, 0));

        if should_lock {
            tracing::warn!(ip = %client_ip, "Admin auth locked after {} failed attempts", MAX_AUTH_FAILS);
        }

        Err(ErrorResponse::new("Unauthorized", "auth_error"))
    }
}

/// 请求 ID 类型，存储在请求扩展中
#[derive(Clone, Debug)]
pub struct RequestId(pub String);
