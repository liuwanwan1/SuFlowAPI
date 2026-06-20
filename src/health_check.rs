/// Provider Key 健康检查：后台定时探测，自动摘除异常 Key
/// 支持连续失败阈值禁用和自动恢复机制
use crate::key_pool::KeyPool;
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;
use tracing::{error, info, warn};

/// 连续失败多少次才禁用 Key
const DISABLE_THRESHOLD: u32 = 3;
/// 连续成功多少次后自动恢复 Key
const RECOVER_THRESHOLD: u32 = 2;
/// 恢复检查间隔（秒），对已禁用 Key 的重试周期
const RECOVER_INTERVAL_SECS: u64 = 300;

/// Key 健康状态（内存计数器，不持久化）
#[derive(Debug)]
struct KeyHealthState {
    /// 连续失败次数
    consecutive_failures: u32,
    /// 连续成功次数（仅对已禁用 Key 计数）
    consecutive_successes: u32,
}

/// 启动健康检查后台任务
pub fn start_health_check(pool: Arc<KeyPool>, client: Client, check_interval_secs: u64) {
    let health_states: Arc<dashmap::DashMap<String, KeyHealthState>> =
        Arc::new(dashmap::DashMap::new());

    // 主检查循环
    let pool_clone = pool.clone();
    let client_clone = client.clone();
    let states_clone = health_states.clone();
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(check_interval_secs));
        // 首次启动后立即执行一次
        ticker.tick().await;

        loop {
            ticker.tick().await;
            run_health_check(&pool_clone, &client_clone, &states_clone).await;
        }
    });

    // 恢复检查循环：定期对已禁用 Key 重试
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(RECOVER_INTERVAL_SECS));
        ticker.tick().await;

        loop {
            ticker.tick().await;
            run_recovery_check(&pool, &client, &health_states).await;
        }
    });

    info!(
        interval_s = check_interval_secs,
        recover_interval_s = RECOVER_INTERVAL_SECS,
        disable_threshold = DISABLE_THRESHOLD,
        recover_threshold = RECOVER_THRESHOLD,
        "Health check task started with recovery mechanism"
    );
}

/// 主健康检查：检查已启用的 Key
async fn run_health_check(
    pool: &KeyPool,
    client: &Client,
    health_states: &dashmap::DashMap<String, KeyHealthState>,
) {
    let status = match pool.status().await {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, "Failed to fetch key pool status for health check");
            return;
        }
    };

    for key in &status.keys {
        if !key.enabled {
            continue; // 跳过已禁用的 Key（由恢复检查处理）
        }

        let base_url = crate::provider_registry::provider_base_url(&key.provider)
            .unwrap_or("https://api.openai.com/v1")
            .to_string();
        let url = format!("{}/models", base_url.trim_end_matches('/'));

        // 获取 Key 的真实 API 密钥
        let api_key = match pool.get_key(&key.id).await {
            Some(k) => k.key,
            None => {
                warn!(key_id = %key.id, "Key not found in pool during health check");
                continue;
            }
        };

        let is_healthy = match client
            .get(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp.status().is_success(),
            Err(e) => {
                warn!(key_id = %key.id, provider = %key.provider, label = %key.label, error = %e, "Health check failed");
                false
            }
        };

        let mut state = health_states
            .entry(key.id.clone())
            .or_insert(KeyHealthState {
                consecutive_failures: 0,
                consecutive_successes: 0,
            });

        if !is_healthy {
            state.consecutive_failures += 1;
            state.consecutive_successes = 0;

            if state.consecutive_failures >= DISABLE_THRESHOLD {
                warn!(
                    key_id = %key.id,
                    provider = %key.provider,
                    label = %key.label,
                    consecutive_failures = state.consecutive_failures,
                    "Provider key health check FAILED {} times — auto-disabling",
                    state.consecutive_failures
                );
                let _ = pool
                    .update_key(
                        &key.id,
                        crate::models::UpdateKeyRequest {
                            enabled: Some(false),
                            rpm_limit: None,
                            tpm_limit: None,
                            label: None,
                        },
                    )
                    .await
                    .map_err(|e| {
                        error!(key_id = %key.id, error = %e, "Failed to disable unhealthy key");
                    });
                // 禁用后重置计数器，让恢复检查从 0 开始
                state.consecutive_failures = 0;
            } else {
                warn!(
                    key_id = %key.id,
                    provider = %key.provider,
                    consecutive_failures = state.consecutive_failures,
                    threshold = DISABLE_THRESHOLD,
                    "Health check failed (not yet at disable threshold)"
                );
            }
        } else {
            // 健康检查通过，重置失败计数
            state.consecutive_failures = 0;
            info!(key_id = %key.id, provider = %key.provider, "Health check passed");
        }
    }

    info!(
        total_keys = status.keys.len(),
        enabled_keys = status.keys.iter().filter(|k| k.enabled).count(),
        "Health check cycle completed"
    );
}

/// 恢复检查：对已禁用的 Key 定期重试，连续成功后自动重新启用
async fn run_recovery_check(
    pool: &KeyPool,
    client: &Client,
    health_states: &dashmap::DashMap<String, KeyHealthState>,
) {
    let status = match pool.status().await {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, "Failed to fetch key pool status for recovery check");
            return;
        }
    };

    let disabled_keys: Vec<_> = status.keys.iter().filter(|k| !k.enabled).collect();
    if disabled_keys.is_empty() {
        return;
    }

    info!(disabled_count = disabled_keys.len(), "Running recovery check for disabled keys");

    for key in disabled_keys {
        let base_url = crate::provider_registry::provider_base_url(&key.provider)
            .unwrap_or("https://api.openai.com/v1")
            .to_string();
        let url = format!("{}/models", base_url.trim_end_matches('/'));

        let api_key = match pool.get_key(&key.id).await {
            Some(k) => k.key,
            None => continue,
        };

        let is_healthy = match client
            .get(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(resp) => resp.status().is_success(),
            Err(_) => false,
        };

        let mut state = health_states
            .entry(key.id.clone())
            .or_insert(KeyHealthState {
                consecutive_failures: 0,
                consecutive_successes: 0,
            });

        if is_healthy {
            state.consecutive_successes += 1;
            state.consecutive_failures = 0;

            if state.consecutive_successes >= RECOVER_THRESHOLD {
                info!(
                    key_id = %key.id,
                    provider = %key.provider,
                    consecutive_successes = state.consecutive_successes,
                    "Disabled key recovered — auto-re-enabling"
                );
                let _ = pool
                    .update_key(
                        &key.id,
                        crate::models::UpdateKeyRequest {
                            enabled: Some(true),
                            rpm_limit: None,
                            tpm_limit: None,
                            label: None,
                        },
                    )
                    .await
                    .map_err(|e| {
                        error!(key_id = %key.id, error = %e, "Failed to re-enable recovered key");
                    });
                state.consecutive_successes = 0;
            } else {
                info!(
                    key_id = %key.id,
                    provider = %key.provider,
                    consecutive_successes = state.consecutive_successes,
                    "Recovery check passed (not yet at recover threshold)"
                );
            }
        } else {
            // 恢复检查失败，重置成功计数
            state.consecutive_successes = 0;
            info!(
                key_id = %key.id,
                provider = %key.provider,
                "Recovery check failed, resetting success counter"
            );
        }
    }
}
