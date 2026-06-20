use crate::config::AppConfig;

use crate::models::{ChatRequest, ErrorResponse, UsageInfo};

use futures::StreamExt;
use reqwest::Client;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;
use std::time::Duration;
use tracing::{debug, error, info};

/// Build a reusable HTTP client with configurable timeouts.
pub fn build_http_client(config: &AppConfig) -> Client {
    Client::builder()
        .timeout(Duration::from_secs(config.request_timeout))
        .connect_timeout(Duration::from_secs(config.connect_timeout))
        .pool_max_idle_per_host(10)
        .build()
        .expect("Failed to build HTTP client")
}

/// Non-streaming proxy: forward request to upstream, return complete response.
pub async fn proxy_chat(
    client: &Client,
    req: &ChatRequest,
    key: &str,
    base_url_override: Option<String>,
) -> Result<(serde_json::Value, UsageInfo), ErrorResponse> {
    let base_url = base_url_override
        .unwrap_or_else(|| default_base_url(&req.provider.clone().unwrap_or_default()));

    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

    // 手动构建 JSON，仅包含非 None 的可选参数，避免覆盖上游默认值
    let mut body = serde_json::json!({
        "model": req.model,
        "messages": req.messages,
        "stream": false,
    });
    if let Some(temp) = req.temperature {
        body["temperature"] = serde_json::Value::from(temp);
    }
    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = serde_json::Value::from(max_tokens);
    }
    // 传递其他可选参数
    if let Some(ref top_p) = req.top_p {
        body["top_p"] = serde_json::Value::from(*top_p);
    }
    if let Some(ref freq_pen) = req.frequency_penalty {
        body["frequency_penalty"] = serde_json::Value::from(*freq_pen);
    }
    if let Some(ref pres_pen) = req.presence_penalty {
        body["presence_penalty"] = serde_json::Value::from(*pres_pen);
    }
    if let Some(ref stop) = req.stop {
        body["stop"] = serde_json::json!(stop);
    }
    if let Some(ref n) = req.n {
        body["n"] = serde_json::Value::from(*n);
    }
    if let Some(ref response_format) = req.response_format {
        body["response_format"] = serde_json::json!(response_format);
    }

    debug!(url = %url, model = %req.model, "Proxying chat request");

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", key))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e, "Upstream request failed");
            // 不暴露内部网络细节（DNS、IP、端口等），仅返回脱敏消息
            ErrorResponse::new(
                "Upstream service unavailable".to_string(),
                "upstream_error",
            )
        })?;

    let status = response.status();
    let response_body: Value = response.json().await.map_err(|e| {
        tracing::error!(error = %e, "Failed to parse upstream response");
        ErrorResponse::new("Upstream returned invalid response", "upstream_error")
    })?;

    if !status.is_success() {
        // 不直接透传上游错误信息给客户端，仅记录日志
        let upstream_msg = response_body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown upstream error")
            .to_string();
        tracing::warn!(status = %status, upstream_error = %upstream_msg, "Upstream API error");
        return Err(ErrorResponse::new(
            format!("Upstream service returned error (HTTP {})", status),
            "upstream_error",
        ));
    }

    let usage = parse_usage(&response_body);
    Ok((response_body, usage))
}

/// Streaming proxy: forward SSE stream from upstream to client.
/// Returns a stream and a shared UsageInfo holder that will be updated
/// when the stream parses a final chunk containing usage data.
/// `stream_done` will be set to true when the stream ends.
pub async fn proxy_chat_stream(
    client: &Client,
    req: &ChatRequest,
    key: &str,
    base_url_override: Option<String>,
    stream_done: Option<Arc<AtomicBool>>,
) -> Result<
    (
        impl futures::Stream<Item = Result<bytes::Bytes, actix_web::Error>>,
        Arc<Mutex<UsageInfo>>,
    ),
    ErrorResponse,
> {
    let base_url = base_url_override
        .unwrap_or_else(|| default_base_url(&req.provider.clone().unwrap_or_default()));

    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));

    // 手动构建 JSON，仅包含非 None 的可选参数，避免覆盖上游默认值
    let mut body = serde_json::json!({
        "model": req.model,
        "messages": req.messages,
        "stream": true,
    });
    if let Some(temp) = req.temperature {
        body["temperature"] = serde_json::Value::from(temp);
    }
    if let Some(max_tokens) = req.max_tokens {
        body["max_tokens"] = serde_json::Value::from(max_tokens);
    }
    if let Some(ref top_p) = req.top_p {
        body["top_p"] = serde_json::Value::from(*top_p);
    }
    if let Some(ref freq_pen) = req.frequency_penalty {
        body["frequency_penalty"] = serde_json::Value::from(*freq_pen);
    }
    if let Some(ref pres_pen) = req.presence_penalty {
        body["presence_penalty"] = serde_json::Value::from(*pres_pen);
    }
    if let Some(ref stop) = req.stop {
        body["stop"] = serde_json::json!(stop);
    }
    if let Some(ref n) = req.n {
        body["n"] = serde_json::Value::from(*n);
    }
    if let Some(ref response_format) = req.response_format {
        body["response_format"] = serde_json::json!(response_format);
    }

    info!(url = %url, model = %req.model, "Proxying streaming chat request");

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", key))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Upstream stream connection failed");
            ErrorResponse::new("Upstream service unavailable", "upstream_error")
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let error_body: Value = response.json().await.unwrap_or_default();
        // 不直接透传上游错误信息给客户端，仅记录日志
        let upstream_msg = error_body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown upstream error")
            .to_string();
        tracing::warn!(status = %status, upstream_error = %upstream_msg, "Upstream API error (stream)");
        return Err(ErrorResponse::new(
            format!("Upstream service returned error (HTTP {})", status),
            "upstream_error",
        ));
    }

    let estimated_usage = estimate_stream_usage(req);
    let usage_holder = Arc::new(Mutex::new(estimated_usage));
    let usage_holder_clone = usage_holder.clone();

    // 包装字节流，解析 SSE 中的 usage 数据，流结束时设置完成标志
    let stream = response
        .bytes_stream()
        .map(move |result| {
            let holder = usage_holder_clone.clone();
            result.map(move |chunk| {
                // 尝试从 SSE chunk 中解析 usage
                try_parse_stream_usage(&chunk, &holder);
                chunk
            }).map_err(|e| actix_web::error::ErrorInternalServerError(e))
        })
        .chain(futures::stream::once(async move {
            // 流结束时设置完成标志
            if let Some(ref done) = stream_done {
                done.store(true, Ordering::Relaxed);
            }
            Ok(bytes::Bytes::new())
        }));

    Ok((stream, usage_holder))
}

pub fn default_base_url(provider: &str) -> String {
    crate::provider_registry::provider_base_url_or_fallback(provider)
}

/// 估算 ChatRequest 的 token 数量（用于配额检查）
pub fn estimate_tokens(req: &ChatRequest) -> u32 {
    let (cjk_chars, ascii_chars) = req.messages.iter().fold((0usize, 0usize), |(cjk, ascii), m| {
        m.content.chars().fold((cjk, ascii), |(c, a), ch| {
            if ch.is_ascii() { (c, a + 1) } else { (c + 1, a) }
        })
    });
    // CJK 字符约 1.5 token/字，ASCII 约 0.25 token/字符
    let prompt_tokens = ((cjk_chars as f64 * 1.5) + (ascii_chars as f64 * 0.25)) as u32;
    let max_out = req.max_tokens.unwrap_or(1024);
    prompt_tokens.max(1) + max_out
}

fn parse_usage(body: &Value) -> UsageInfo {
    body.get("usage")
        .map(|u| UsageInfo {
            prompt_tokens: u["prompt_tokens"].as_u64().unwrap_or(0) as u32,
            completion_tokens: u["completion_tokens"].as_u64().unwrap_or(0) as u32,
            total_tokens: u["total_tokens"].as_u64().unwrap_or(0) as u32,
        })
        .unwrap_or_default()
}

fn estimate_stream_usage(req: &ChatRequest) -> UsageInfo {
    // 区分中英文字符估算 token
    let (cjk_chars, ascii_chars) = req.messages.iter().fold((0usize, 0usize), |(cjk, ascii), m| {
        m.content.chars().fold((cjk, ascii), |(c, a), ch| {
            if ch.is_ascii() { (c, a + 1) } else { (c + 1, a) }
        })
    });
    let prompt_tokens = ((cjk_chars as f64 * 1.5) + (ascii_chars as f64 * 0.25)) as u32;
    let max_completion = req.max_tokens.unwrap_or(1024);

    UsageInfo {
        prompt_tokens,
        completion_tokens: 0,
        total_tokens: prompt_tokens + max_completion,
    }
}

/// 尝试从 SSE 字节流中解析 usage 信息
/// OpenAI 兼容格式: data: {"choices":[], "usage":{...}}
fn try_parse_stream_usage(chunk: &bytes::Bytes, holder: &Arc<Mutex<UsageInfo>>) {
    let text = String::from_utf8_lossy(chunk);
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data: ") {
            if data.trim() == "[DONE]" {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(data.trim()) {
                if let Some(_usage) = parsed.get("usage") {
                    let new_usage = parse_usage(&parsed);
                    if new_usage.total_tokens > 0 {
                        if let Ok(mut guard) = holder.try_lock() {
                            *guard = new_usage;
                        }
                    }
                }
            }
        }
    }
}
