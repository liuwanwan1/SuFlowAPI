use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// ── 公共工具函数 ──

/// 遮蔽 API Key，仅保留前4和后4字符
pub fn mask_key(key: &str) -> String {
    if key.len() <= 8 { return "****".to_string(); }
    format!("{}****{}", &key[..4], &key[key.len()-4..])
}

/// 解析 UUID 字符串，失败时返回 sqlx 错误
pub fn uuid_or_err(id: &str) -> Result<Uuid, sqlx::Error> {
    Uuid::parse_str(id).map_err(|e| sqlx::Error::Protocol(format!("Invalid UUID: {}", e)))
}

// ── API Key ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub provider: String,
    pub key: String,
    pub base_url: Option<String>,
    pub label: String,
    pub enabled: bool,
    /// Requests per minute limit
    pub rpm_limit: u32,
    /// Tokens per minute limit (estimated)
    pub tpm_limit: u32,
    pub created_at: DateTime<Utc>,
}

/// Runtime stats for a key (not persisted, in-memory only)
#[derive(Debug, Default)]
pub struct KeyStats {
    pub total_requests: u64,
    pub total_tokens: u64,
    pub last_used: Option<DateTime<Utc>>,
    /// Rolling window: requests in current minute
    pub current_minute_requests: u32,
    pub current_minute_start: DateTime<Utc>,
}

// ── Chat API ──

#[derive(Debug, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Override provider selection
    pub provider: Option<String>,
    /// 核采样参数
    #[serde(default)]
    pub top_p: Option<f32>,
    /// 频率惩罚
    #[serde(default)]
    pub frequency_penalty: Option<f32>,
    /// 存在惩罚
    #[serde(default)]
    pub presence_penalty: Option<f32>,
    /// 停止序列
    #[serde(default)]
    pub stop: Option<Vec<String>>,
    /// 生成候选数
    #[serde(default)]
    pub n: Option<u32>,
    /// 响应格式
    #[serde(default)]
    pub response_format: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    pub usage: Option<UsageInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChatChoice {
    pub index: u32,
    pub message: ChatMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UsageInfo {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

// ── Admin API ──

#[derive(Debug, Deserialize)]
pub struct AddKeyRequest {
    pub provider: String,
    pub key: String,
    pub base_url: Option<String>,
    pub label: String,
    #[serde(default = "default_rpm")]
    pub rpm_limit: u32,
    #[serde(default = "default_tpm")]
    pub tpm_limit: u32,
}

fn default_rpm() -> u32 { 60 }
fn default_tpm() -> u32 { 100000 }

#[derive(Debug, Serialize)]
pub struct KeyInfo {
    pub id: String,
    pub provider: String,
    pub base_url: Option<String>,
    pub label: String,
    pub enabled: bool,
    pub rpm_limit: u32,
    pub tpm_limit: u32,
    pub stats: KeyStatsSnapshot,
}

#[derive(Debug, Serialize, Clone)]
pub struct KeyStatsSnapshot {
    pub total_requests: u64,
    pub total_tokens: u64,
    pub current_rpm: u32,
}

#[derive(Debug, Serialize)]
pub struct PoolStatus {
    pub total_keys: usize,
    pub active_keys: usize,
    pub keys: Vec<KeyInfo>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateKeyRequest {
    pub enabled: Option<bool>,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
    pub label: Option<String>,
}

// ── Error ──

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub code: Option<String>,
}


impl std::fmt::Display for ErrorResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.error.error_type, self.error.message)
    }
}

impl actix_web::ResponseError for ErrorResponse {
    fn status_code(&self) -> actix_web::http::StatusCode {
        match self.error.error_type.as_str() {
            "auth_error" => actix_web::http::StatusCode::UNAUTHORIZED,
            "rate_limit" | "quota_exceeded" => actix_web::http::StatusCode::TOO_MANY_REQUESTS,
            "not_found" => actix_web::http::StatusCode::NOT_FOUND,
            "provider_denied" => actix_web::http::StatusCode::FORBIDDEN,
            _ => actix_web::http::StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> actix_web::HttpResponse {
        actix_web::HttpResponse::build(self.status_code()).json(self)
    }
}

impl ErrorResponse {
    pub fn new(message: impl Into<String>, error_type: impl Into<String>) -> Self {
        Self {
            error: ErrorDetail {
                message: message.into(),
                error_type: error_type.into(),
                code: None,
            },
        }
    }

    pub fn with_code(message: impl Into<String>, error_type: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            error: ErrorDetail {
                message: message.into(),
                error_type: error_type.into(),
                code: Some(code.into()),
            },
        }
    }

    /// 从数据库错误创建，自动记录详细日志
    pub fn from_db(e: impl std::fmt::Display, context: &str) -> Self {
        tracing::error!(error = %e, context = context, "Database operation failed");
        Self::new(format!("Internal error: {}", context), "db_error")
    }

    /// 从上游错误创建
    pub fn from_upstream(status: u16, body: &str) -> Self {
        tracing::warn!(status, body, "Upstream API error");
        Self::with_code(format!("Upstream returned {}", status), "upstream_error", format!("http_{}", status))
    }

    /// 内部错误（不暴露细节给客户端）
    pub fn internal(context: &str) -> Self {
        tracing::error!(context = context, "Internal server error");
        Self::new("An internal error occurred", "internal_error")
    }
}

// ── User Key (generated key for end users, maps to real provider keys) ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserKey {
    pub id: String,
    /// The key string users put in their client
    pub key: String,
    pub label: String,
    pub enabled: bool,
    /// Which providers this key can access (empty = all)
    pub allowed_providers: Vec<String>,
    /// Daily token limit
    pub daily_token_limit: u64,
    /// Monthly token limit
    pub monthly_token_limit: u64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// 过期时间，None 表示永不过期
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Default)]
pub struct UserKeyStats {
    pub total_requests: u64,
    pub total_tokens: u64,
    pub today_tokens: u64,
    pub today_date: chrono::NaiveDate,
    pub this_month_tokens: u64,
    pub this_month: u32,
}

#[derive(Debug, Serialize)]
pub struct UserKeyInfo {
    pub id: String,
    /// Plaintext key is returned only once when a key is created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub key_masked: String,
    pub label: String,
    pub enabled: bool,
    pub allowed_providers: Vec<String>,
    pub daily_token_limit: u64,
    pub monthly_token_limit: u64,
    pub stats: UserKeyStatsSnapshot,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// 过期时间，None 表示永不过期
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize, Default, Clone)]
pub struct UserKeyStatsSnapshot {
    pub total_requests: u64,
    pub total_tokens: u64,
    pub today_tokens: u64,
    pub daily_remaining: u64,
    pub monthly_remaining: u64,
}

#[derive(Debug, Deserialize)]
pub struct CreateUserKeyRequest {
    pub label: String,
    #[serde(default)]
    pub allowed_providers: Vec<String>,
    #[serde(default = "default_daily_limit")]
    pub daily_token_limit: u64,
    #[serde(default = "default_monthly_limit")]
    pub monthly_token_limit: u64,
    /// 过期时间，None 表示永不过期
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn default_daily_limit() -> u64 { 1_000_000 }
fn default_monthly_limit() -> u64 { 10_000_000 }

#[derive(Debug, Deserialize)]
pub struct UpdateUserKeyRequest {
    pub enabled: Option<bool>,
    pub label: Option<String>,
    pub allowed_providers: Option<Vec<String>>,
    pub daily_token_limit: Option<u64>,
    pub monthly_token_limit: Option<u64>,
    /// 过期时间：外层 Some 表示要更新，内层 None 表示清除过期时间（永不过期）
    pub expires_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
}

#[derive(Debug, Serialize)]
pub struct UserKeyListResponse {
    pub keys: Vec<UserKeyInfo>,
}

// ── Usage Tracking ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UsageRecord {
    pub timestamp: chrono::NaiveDateTime,
    pub key_id: String,
    pub is_user_key: bool,
    pub key_label: String,
    pub provider: String,
    pub model: String,
    pub tokens: u32,
    pub latency_ms: u64,
    pub is_error: bool,
    pub error_msg: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UsageSnapshot {
    pub key_id: String,
    pub rpm_current: u32,
    pub rpm_5min_avg: u32,
    pub rpm_1h_avg: u32,
    pub tokens_today: u64,
    pub total_requests: usize,
    pub total_tokens: u64,
    pub error_rate: f64,
    pub avg_latency_ms: u64,
    pub recent_requests: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct UsageReport {
    pub provider_keys: Vec<UsageSnapshot>,
    pub user_keys: Vec<UsageSnapshot>,
    pub total_requests_today: u64,
    pub total_tokens_today: u64,
}

// ── Anomaly Detection ──

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum AnomalyRule {
    #[serde(rename = "rpm_spike")]
    RpmSpike,
    #[serde(rename = "high_error_rate")]
    HighErrorRate,
    #[serde(rename = "latency_spike")]
    LatencySpike,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnomalyAlert {
    pub key_id: String,
    pub rule: AnomalyRule,
    pub severity: String,
    pub message: String,
    pub detected_at: chrono::NaiveDateTime,
    pub acknowledged: bool,
}

#[derive(Debug, Serialize)]
pub struct AlertListResponse {
    pub active_count: usize,
    pub alerts: Vec<AnomalyAlert>,
}
