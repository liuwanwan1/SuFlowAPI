/// Provider 注册表：统一管理 Provider 的 Base URL 映射和已知 Provider 列表

/// 已知 Provider 列表及其 Base URL
const KNOWN_PROVIDERS: &[(&str, &str)] = &[
    ("openai", "https://api.openai.com/v1"),
    ("deepseek", "https://api.deepseek.com/v1"),
    ("zhipu", "https://open.bigmodel.cn/api/paas/v4"),
    ("glm", "https://open.bigmodel.cn/api/paas/v4"),
    ("moonshot", "https://api.moonshot.cn/v1"),
    ("qwen", "https://dashscope.aliyuncs.com/compatible-mode/v1"),
    ("tongyi", "https://dashscope.aliyuncs.com/compatible-mode/v1"),
    ("claude", "https://api.anthropic.com/v1"),
    ("anthropic", "https://api.anthropic.com/v1"),
];

/// 获取 Provider 的默认 Base URL
/// 合并了 proxy.rs 和 health_check.rs 中原有的两份映射
pub fn provider_base_url(provider: &str) -> Option<&'static str> {
    let lower = provider.to_lowercase();
    for &(name, url) in KNOWN_PROVIDERS {
        if lower == name {
            return Some(url);
        }
    }
    None
}

/// 获取 Provider 的默认 Base URL，未知 Provider 使用回退 URL
pub fn provider_base_url_or_fallback(provider: &str) -> String {
    match provider_base_url(provider) {
        Some(url) => url.to_string(),
        None => format!("https://api.{}.com/v1", provider.to_lowercase()),
    }
}

/// 已知 Provider 名称列表（用于验证）
pub fn known_provider_names() -> Vec<&'static str> {
    KNOWN_PROVIDERS.iter().map(|&(name, _)| name).collect()
}

/// 验证 Provider 是否在已知列表中
/// 返回 (is_known, canonical_name)
/// 如果 Provider 有别名（如 glm -> zhipu），返回规范名
pub fn validate_provider(provider: &str) -> (bool, &'static str) {
    let lower = provider.to_lowercase();
    for &(name, _) in KNOWN_PROVIDERS {
        if lower == name {
            return (true, name);
        }
    }
    (false, "unknown")
}

/// 获取 Provider 的规范名（合并别名）
/// glm -> zhipu, tongyi -> qwen, anthropic -> claude
pub fn canonical_provider(provider: &str) -> String {
    let lower = provider.to_lowercase();
    match lower.as_str() {
        "glm" => "zhipu".to_string(),
        "tongyi" => "qwen".to_string(),
        "anthropic" => "claude".to_string(),
        other => other.to_string(),
    }
}
