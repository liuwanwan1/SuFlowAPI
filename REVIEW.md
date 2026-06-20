# SuFlow API — 架构评估报告

> 评估日期：2026-06-13
>
> 评估范围：全部源码（src/ + migrations/）

---

## 一、总体评价

SuFlow API 作为一个 LLM API Key 中转分发平台，架构设计意图清晰，双层 Key 体系 + 负载均衡 + 异常检测的组合覆盖了核心需求。但在代码实现层面存在若干性能瓶颈、安全隐患和可维护性问题，需要分优先级逐步修复。

| 维度 | 评分 | 说明 |
|------|------|------|
| 架构设计 | ★★★★☆ | 双层 Key + 负载均衡 + 异常检测，设计完整 |
| 代码质量 | ★★★☆☆ | 重复代码多、逐字段更新、HTTP Client 重复创建 |
| 性能 | ★★★☆☆ | 无缓存、全表扫描、N+1 查询、分区未自动化 |
| 安全 | ★★★☆☆ | CORS 全开、admin 鉴权简单、Key 明文存储 |
| 可维护性 | ★★★☆☆ | check_admin 重复、错误处理粗糙、未用表 |
| 可扩展性 | ★★★★☆ | 模块划分清晰，新增 Provider 方便 |

---

## 二、做得好的部分

### 2.1 双层 Key 体系设计清晰

Provider Key（真实 LLM API Key）与 User Key（虚拟分发 Key）完全隔离，用户永远接触不到真实密钥。User Key 支持 provider 权限控制和日/月配额，安全模型合理。

### 2.2 智能 Key 选择

基于实时 RPM 利用率的 SQL 负载均衡（`select_key()`），比随机/轮询更实用：

```sql
SELECT k.id, k.key FROM provider_keys k
LEFT JOIN LATERAL (
    SELECT COUNT(*)::float / k.rpm_limit AS util
    FROM usage_records u
    WHERE u.key_id = k.id::text AND u.timestamp > now() - INTERVAL '1 minute'
) rpm ON true
WHERE k.enabled = true AND k.provider = $1 AND COALESCE(rpm.util, 0) < 1.0
ORDER BY COALESCE(rpm.util, 0) ASC
LIMIT 1
```

### 2.3 异常检测内置

不依赖外部监控，每次请求后异步触发 3 条规则（RPM 飙升 / 高错误率 / 延迟尖峰），开箱即用，带去重和自动过期清理。

### 2.4 OpenAI 兼容接口

`/v1/chat/completions` 完全兼容 OpenAI 格式，客户端只需替换 base_url 和 API Key 即可接入，迁移成本极低。

### 2.5 流式透传完整

SSE 字节流直接 pipe 到客户端，不在服务端缓冲全量响应，内存友好。

---

## 三、问题与风险

### P0 — 严重问题（影响正确性或性能）

#### 3.1 每次请求都新建 HTTP Client

**位置**：`src/handlers/chat.rs:59`

```rust
let http_client = build_http_client(&config);  // 每次请求都 Client::builder().build()
```

**问题**：
- 重复创建连接池，无法复用 TCP 连接（reqwest Client 内部维护连接池）
- 每次 build 有 TLS 配置等开销
- 高并发下资源浪费严重

**修复方案**：在 `main.rs` 启动时创建一次，通过 `web::Data<Client>` 注入。

---

#### 3.2 Key 选择存在竞态条件

**位置**：`src/key_pool.rs:69-85`

**问题**：`select_key()` 是纯 SQL 查询，高并发下多个请求可能同时选中同一个"最低利用率"Key，导致该 Key 瞬间过载。查询与实际使用之间没有原子性保证。

**修复方案**：
- 方案 A：应用层乐观锁 — 选中后先原子递增计数器，再使用
- 方案 B：引入内存缓存层（如 DashMap 计数器），减少 DB 查询同时提供原子性
- 方案 C：使用 PostgreSQL `SELECT ... FOR UPDATE SKIP LOCKED` 实现行级锁

---

#### 3.3 流式场景下用量记录不准确

**位置**：`src/handlers/chat.rs:62-66`

```rust
// 流还没结束就记录了用量
let (byte_stream, usage) = proxy::proxy_chat_stream(...).await?;
let actual_tokens = usage.total_tokens.max(estimated_tokens);
let _ = usage_tracker.record(...).await;  // 此时流才刚开始传输
```

**问题**：
- 流式请求在发起后立即记录用量，实际 token 数未知
- 如果流中途失败，用量仍然被计入了
- 估算值与实际值可能偏差较大

**修复方案**：
- 短期：在流结束后通过回调记录实际用量（解析 SSE 最后一个 chunk 的 usage 字段）
- 长期：实现流式响应的 wrapper，在流完成时触发记录

---

### P1 — 重要问题（影响可维护性或扩展性）

#### 3.4 用量统计查询全表扫描

**位置**：`src/usage_tracker.rs:127-134`

```rust
// 无时间范围限制，数据量增长后越来越慢
let total: (i64, i64) = sqlx::query_as(
    "SELECT COALESCE(COUNT(*),0), COALESCE(SUM(tokens),0) FROM usage_records WHERE key_id = $1"
).bind(id).fetch_one(&self.db).await?;
```

**问题**：
- `key_stats()` 无时间范围限制，全表聚合
- `all_snapshots()` 是 N+1 查询模式（先查所有 key_id，再逐个查统计）
- 数据量增长后响应时间急剧恶化

**修复方案**：
- 利用已有的 `key_usage_hourly` 预计算表，定时聚合写入
- 历史统计从 hourly 表查询，近期统计从 usage_records 查询
- `all_snapshots()` 改为单条 SQL 批量聚合

---

#### 3.5 分区表未自动化

**位置**：`migrations/001_init.sql:60-65`

```sql
-- 只创建了 2025 年 6-8 月的分区
CREATE TABLE IF NOT EXISTS usage_records_2025_06 PARTITION OF usage_records ...;
CREATE TABLE IF NOT EXISTS usage_records_2025_07 PARTITION OF usage_records ...;
CREATE TABLE IF NOT EXISTS usage_records_2025_08 PARTITION OF usage_records ...;
```

**问题**：2025 年 9 月及之后的分区不存在，**新数据将插入失败**，导致服务不可用。

**修复方案**：
- 方案 A：使用 pg_partman 扩展自动管理分区
- 方案 B：应用层定时任务，每月自动创建下月分区
- 方案 C：在应用启动时检查并创建当前/下月分区

---

#### 3.6 `check_admin()` 重复实现 3 次

**位置**：
- `src/handlers/admin.rs:6-12`
- `src/handlers/usage.rs:6-12`
- `src/handlers/user_key.rs:6-12`

**问题**：完全相同的 `check_admin()` 函数复制粘贴了 3 次，违反 DRY 原则。

**修复方案**：提取为 Actix middleware 或自定义 extractor：

```rust
// 方案：自定义 FromRequest extractor
struct AdminAuth;

impl FromRequest for AdminAuth {
    type Error = ErrorResponse;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let config = req.app_data::<web::Data<AppConfig>>().unwrap();
        let auth = req.headers().get("Authorization")
            .and_then(|v| v.to_str().ok()).unwrap_or("");
        if auth == format!("Bearer {}", config.admin_api_key) {
            ok(AdminAuth)
        } else {
            err(ErrorResponse::new("Unauthorized", "auth_error"))
        }
    }
}
```

---

#### 3.7 update_key 逐字段更新

**位置**：`src/key_pool.rs:46-64`

```rust
if let Some(enabled) = req.enabled {
    sqlx::query("UPDATE provider_keys SET enabled = $1 WHERE id = $2").execute(...).await?;
}
if let Some(rpm) = req.rpm_limit {
    sqlx::query("UPDATE provider_keys SET rpm_limit = $1 WHERE id = $2").execute(...).await?;
}
// ... 最多 4 次数据库往返
```

**问题**：每个字段单独执行一条 UPDATE SQL，4 个字段就是 4 次数据库往返。

**修复方案**：合并为单条 SQL：

```sql
UPDATE provider_keys SET
    enabled     = COALESCE($1, enabled),
    rpm_limit   = COALESCE($2, rpm_limit),
    tpm_limit   = COALESCE($3, tpm_limit),
    label       = COALESCE($4, label)
WHERE id = $5
```

同样的问题也存在于 `user_key.rs` 的 `update_key()`。

---

#### 3.8 CORS 全开放

**位置**：`src/main.rs:49-50`

```rust
let cors = Cors::default()
    .allow_any_origin().allow_any_method().allow_any_header().max_age(3600);
```

**问题**：生产环境下任何网站都可以跨域调用管理接口，存在 CSRF 风险。

**修复方案**：从配置中读取允许的 origin 列表，至少管理接口应限制来源。

---

### P2 — 改进建议（提升质量）

#### 3.9 缺少缓存层

`select_key()`、`check_quota()`、`key_stats()` 都是直接查 DB，高频场景下会成为瓶颈。特别是 `select_key()` 每次请求都要执行 LATERAL JOIN 子查询。

**建议**：
- RPM 统计用内存计数器（已有 DashMap 基础设施）
- Key 列表缓存 + TTL
- 配额检查可用内存计数器 + 定期同步 DB

---

#### 3.10 无 Provider Key 健康检查

Key 失效后只能等请求失败才发现，没有主动探测机制。

**建议**：增加后台定时任务，对每个 Provider Key 发送轻量级探测请求（如 models 列表），自动摘除异常 Key 并告警。

---

#### 3.11 错误处理粗糙

大量 `.map_err(|e| ErrorResponse::new(e.to_string(), "db_error"))`，丢失了原始错误上下文，不利于排查。

**建议**：
- 使用 `tracing::error!()` 记录完整错误链
- 区分数据库连接错误、查询错误、约束冲突等
- 对上游错误保留原始 error code

---

#### 3.12 `key_usage_hourly` 表未使用

建了预计算表但代码中没有任何写入/查询逻辑，形同虚设。

**建议**：实现定时聚合任务，将 usage_records 按小时聚合写入，统计查询改为从 hourly 表读取。

---

#### 3.13 流式 token 估算过于粗糙

`chars * 0.5` 对中文严重低估（1 个汉字约 1-2 token），应按 provider/model 区分估算系数。

**建议**：至少区分中文字符（1 字符 ≈ 1.5 token）和英文字符（1 字符 ≈ 0.25 token）。

---

#### 3.14 缺少优雅关闭

`HttpServer::run()` 没有处理 graceful shutdown 信号，正在进行的流式请求可能被截断。

**建议**：监听 SIGTERM/SIGINT，设置 shutdown 超时等待活跃请求完成。

---

## 四、修复优先级排序

| 优先级 | 编号 | 问题 | 影响范围 | 修复难度 |
|--------|------|------|----------|----------|
| **P0** | 3.1 | HTTP Client 重复创建 | 性能 | 低 |
| **P0** | 3.5 | 分区表未自动化 | 可用性 | 中 |
| **P0** | 3.3 | 流式用量记录不准确 | 计费准确性 | 高 |
| **P0** | 3.2 | Key 选择竞态条件 | 负载均衡准确性 | 中 |
| **P1** | 3.4 | 用量统计全表扫描 | 性能 | 中 |
| **P1** | 3.6 | check_admin 重复 | 可维护性 | 低 |
| **P1** | 3.7 | update_key 逐字段更新 | 性能 | 低 |
| **P1** | 3.8 | CORS 全开放 | 安全 | 低 |
| **P2** | 3.9 | 缺少缓存层 | 性能 | 高 |
| **P2** | 3.10 | 无 Key 健康检查 | 可靠性 | 中 |
| **P2** | 3.11 | 错误处理粗糙 | 可维护性 | 低 |
| **P2** | 3.12 | hourly 表未使用 | 性能 | 中 |
| **P2** | 3.13 | token 估算粗糙 | 计费准确性 | 低 |
| **P2** | 3.14 | 缺少优雅关闭 | 可靠性 | 低 |

**建议修复顺序**：3.1 → 3.5 → 3.6 → 3.7 → 3.8 → 3.3 → 3.2 → 3.4 → 其余

---

## 五、架构演进建议

### 5.1 短期（1-2 周）

- 修复 P0 问题（HTTP Client 复用、分区自动化）
- 提取 admin 鉴权中间件
- 合并 update SQL
- 收紧 CORS 配置

### 5.2 中期（1-2 月）

- 引入缓存层（内存计数器 + TTL 缓存）
- 实现流式用量准确记录
- 实现 `key_usage_hourly` 聚合任务
- 添加 Provider Key 健康检查
- 改进错误处理链

### 5.3 长期（3+ 月）

- Key 选择改为内存计数器 + 后台同步，减少 DB 压力
- 支持 API Key 加密存储（目前明文）
- 实现多租户隔离
- 添加请求/响应日志审计
- 支持 OpenAI 之外的 API 格式（如 Anthropic 原生格式）
