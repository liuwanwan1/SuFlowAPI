# SuFlow API 平台架构文档 (v0.2.0)

## 一、项目定位

**LLM API Key 中转/分发平台** —— 纯 Rust 后端服务，提供多 LLM Provider API Key 的统一池化管理与智能分发。

### 核心价值

- 多 Provider（OpenAI、DeepSeek、智谱、Moonshot、通义千问、Claude）API Key 统一池化
- **双层 Key 隔离**：Provider Key（上游真实密钥）vs User Key（虚拟分发密钥）
- 对外暴露 **OpenAI 兼容接口**，终端用户零迁移成本
- 智能负载均衡、SSE 流式透传、信封加密、异常检测

---

## 二、技术栈

| 层级 | 技术 | 版本 | 用途 |
|------|------|------|------|
| 语言 | Rust | 2021 Edition | 系统语言 |
| Web 框架 | Actix-web | 4.x | HTTP 服务 |
| 异步运行时 | Tokio | 1.x | 异步 I/O |
| 数据库 | PostgreSQL | 14+ | 主数据库 |
| 数据库驱动 | SQLx | 0.8 | 异步编译期 SQL 检查 |
| 缓存 | Redis | 可选 | 二级缓存（连接失败降级为纯内存） |
| Redis 驱动 | deadpool-redis + redis | 0.20 / 0.27 | 连接池管理 |
| HTTP 客户端 | Reqwest | 0.12 | 上游 LLM Provider 代理 |
| 加密 | AES-256-GCM + HKDF-SHA256 | — | 信封加密 |
| 并发容器 | DashMap | 6.x | 高并发 HashMap |
| 序列化 | Serde + serde_json | 1 | JSON 处理 |
| 时间 | Chrono | 0.4 | 时间处理 |
| UUID | uuid | 1 | Key ID 生成 |
| 日志 | tracing + tracing-subscriber | 0.1 / 0.3 | 结构化日志 |
| 常量时间比较 | constant_time_eq | 0.3 | 防时序攻击 |
| 前端 | 原生 HTML/CSS/JS | — | 单文件 admin.html |

---

## 三、目录结构

```
clove api/
├── Cargo.toml              # Rust 项目配置与依赖
├── Cargo.lock              # 依赖锁定文件
├── .env.example            # 环境变量模板
├── .gitignore
├── admin.html              # 管理后台单页应用
├── README.md               # 快速入门
├── HANDOVER.md             # 项目交接文档
├── REVIEW.md               # 代码审查/评估报告
├── migrations/             # 数据库迁移脚本
│   ├── 001_init.sql        # 初始表结构 (5张表)
│   ├── 002_add_expires_at.sql
│   ├── 003_envelope_encryption.sql
│   └── 004_user_key_hash.sql
└── src/                    # 全部源代码
    ├── main.rs             # 入口: 启动/路由/定时任务/优雅关闭
    ├── config.rs           # 环境变量配置加载与校验
    ├── models.rs           # 全部数据结构与错误类型
    ├── crypto.rs           # 信封加密引擎
    ├── middleware.rs        # Admin 认证中间件 + RequestId
    ├── key_pool.rs         # Provider Key 池管理 + 智能选择
    ├── user_key.rs         # User Key 管理 + SHA-256 哈希认证
    ├── proxy.rs            # 上游 HTTP 代理 (流式/非流式)
    ├── provider_registry.rs # Provider 注册表
    ├── health_check.rs     # Provider Key 健康检查
    ├── rate_limiter.rs     # 滑动窗口限速器
    ├── redis.rs            # Redis 缓存管理器
    ├── usage_tracker.rs    # 用量追踪 + 小时聚合 + 异常检测
    └── handlers/           # HTTP 请求处理器
        ├── mod.rs
        ├── chat.rs         # 核心 Chat Completions 接口
        ├── admin.rs        # Provider Key CRUD + 加密管理
        ├── user_key.rs     # User Key CRUD
        └── usage.rs        # 用量查询 + 告警管理
```

---

## 四、模块架构

```
                          main.rs (入口)
                              │
          ┌───────────────────┼───────────────────┐
          │                   │                   │
     config.rs          middleware.rs        handlers/
     (配置加载)         (认证/RequestId)    (HTTP处理)
          │                   │                   │
          └───────────────────┼───────────────────┘
                              │
          ┌───────────────────┼───────────────────┐
          │         │         │         │         │
     key_pool.rs  user_key.rs proxy.rs rate_limiter.rs
     (Provider    (User Key  (HTTP代理) (限速器)
      Key池)      管理)
          │         │         │         │
          └───────────────────┼───────────────────┘
                              │
          ┌───────────────────┼───────────────────┐
          │         │         │         │         │
     crypto.rs  redis.rs  health_check.rs usage_tracker.rs
     (加密引擎) (缓存)    (健康检查)     (用量追踪)
          │         │         │         │
          └───────────────────┼───────────────────┘
                              │
                   provider_registry.rs
                   (Provider映射注册表)
```

### 模块职责

| 模块 | 职责 | 关键实现 |
|------|------|---------|
| `main.rs` | 应用入口 | 初始化日志/配置/DB/Redis、创建核心组件、注册路由、启动定时任务、SIGTERM/SIGINT 优雅关闭 (30s timeout) |
| `config.rs` | 配置管理 | 从 .env 读取 15 个配置项，启动时校验强度（ADMIN_API_KEY ≥ 16字符、ENCRYPTION_KEY ≥ 32字符） |
| `models.rs` | 数据模型 | 全部数据结构：ApiKey、UserKey、ChatRequest/Response、ErrorResponse、UsageRecord、UsageSnapshot、AnomalyAlert 等 |
| `crypto.rs` | 加密引擎 | KMS trait → LocalKms 实现 → EnvelopeCrypto，HKDF-SHA256 派生 KEK，每条记录独立 DEK，支持密钥轮换 |
| `middleware.rs` | 认证中间件 | Bearer Token 认证 + constant_time_eq 防时序攻击 + IP 暴力破解锁（5次/IP→锁定60s）、请求 ID 传递 |
| `key_pool.rs` | Provider Key 池 | CRUD、信封加密/解密、DashMap 缓存 + Redis 二级缓存、内存原子计数器、加权随机选择 |
| `user_key.rs` | User Key 池 | CRUD、SHA-256 哈希存储+认证、Provider 白名单、Redis 原子配额计数 + DB 回退 |
| `proxy.rs` | HTTP 代理 | 非流式 proxy_chat + 流式 SSE proxy_chat_stream、token 实时解析（CJK 1.5/字，ASCII 0.25/字符） |
| `provider_registry.rs` | Provider 注册表 | 9个已知 Provider 映射、别名合并（glm→zhipu, tongyi→qwen, anthropic→claude） |
| `health_check.rs` | 健康检查 | 5分钟探测 /models，3次连续失败自动禁用，2次连续成功自动恢复 |
| `rate_limiter.rs` | 限速器 | User Key + IP 双重限速、Redis Lua 原子滑动窗口优先 + DashMap 回退 |
| `redis.rs` | 缓存管理 | 连接池、通用 get/set/del、Lua 原子操作、统一命名空间管理 |
| `usage_tracker.rs` | 用量追踪 | record、Redis 快照缓存、小时聚合 (INSERT..ON CONFLICT)、3条异常规则检测、告警去重 |

---

## 五、数据模型

### 核心表结构

| 表名 | 用途 | 关键字段 |
|------|------|---------|
| `provider_keys` | 上游 Provider 真实 API Key | id(UUID), provider, key(加密), base_url, enabled, rpm_limit, tpm_limit, encryption_version |
| `user_keys` | 终端用户虚拟 Key | id(UUID), key_hash(SHA-256), enabled, allowed_providers[], daily/monthly_token_limit, expires_at |
| `usage_records` | 每次请求用量记录 (按月RANGE分区) | id(BIGSERIAL), timestamp, key_id, is_user_key, provider, model, tokens, latency_ms, is_error |
| `anomaly_alerts` | 异常告警 (去重) | key_id, rule, severity, message, acknowledged (唯一约束: key_id+rule WHERE not acknowledged) |
| `key_usage_hourly` | 小时聚合统计 | key_id, hour, model, request_count, total_tokens, error_count, avg_latency_ms |

---

## 六、路由表

### OpenAI 兼容接口

| 方法 | 路径 | Handler | 认证 |
|------|------|---------|------|
| POST | `/v1/chat/completions` | `chat::chat_completions` | User Key (Bearer) |

### 系统接口

| 方法 | 路径 | Handler | 认证 |
|------|------|---------|------|
| GET | `/health` | 内联 | 无 |
| GET | `/metrics` | `metrics_handler` | Admin Key |
| GET | `/admin` | `serve_admin_ui` | 无 |

### Admin API

| 方法 | 路径 | Handler | 说明 |
|------|------|---------|------|
| GET | `/api/v1/admin/keys` | `admin::list_keys` | Provider Key 列表 |
| POST | `/api/v1/admin/keys` | `admin::add_key` | 添加 Provider Key |
| PATCH | `/api/v1/admin/keys/{id}` | `admin::update_key` | 更新 Provider Key |
| DELETE | `/api/v1/admin/keys/{id}` | `admin::delete_key` | 删除 Provider Key |
| GET | `/api/v1/admin/user-keys` | `user_key::list` | User Key 列表 |
| POST | `/api/v1/admin/user-keys` | `user_key::create` | 创建 User Key |
| PATCH | `/api/v1/admin/user-keys/{id}` | `user_key::update` | 更新 User Key |
| DELETE | `/api/v1/admin/user-keys/{id}` | `user_key::delete` | 删除 User Key |
| GET | `/api/v1/admin/usage` | `usage::usage_report` | 用量报告 |
| GET | `/api/v1/admin/usage/{key_id}` | `usage::key_usage` | 单 Key 用量 |
| GET | `/api/v1/admin/usage/{key_id}/records` | `usage::key_records` | 最近请求记录 |
| GET | `/api/v1/admin/alerts` | `usage::active_alerts` | 活跃告警 |
| GET | `/api/v1/admin/alerts/{key_id}` | `usage::key_alerts` | 单 Key 告警 |
| POST | `/api/v1/admin/alerts/{key_id}/{idx}` | `usage::ack_alert` | 确认告警 |
| GET | `/api/v1/admin/health` | `admin::health` | 健康检查状态 |
| GET | `/api/v1/admin/encryption` | `admin::encryption_status` | 加密状态 |
| POST | `/api/v1/admin/encryption/migrate` | `admin::migrate_encryption` | 加密迁移 |

> `/admin/*` 旧路径向后兼容，映射到相同 handler。

---

## 七、请求处理核心链路

以 `POST /v1/chat/completions` 为例：

```
 1. extract_bearer()          从 Authorization 头提取 User Key
 2. user_key_pool.authenticate()  SHA-256 哈希 + constant_time_eq 验证
 3. rate_limiter.check_ip()    IP 级限速 (120 RPM, Redis→DashMap)
 4. rate_limiter.check()       User Key 级别限速
 5. user_key_pool.can_use_provider()  Provider 白名单检查
 6. user_key_pool.check_quota()  Redis 原子计数器 → DB 聚合 (日/月)
 7. key_pool.select_key()      DashMap→Redis→DB, 加权随机选最小利用率 Key
 8. proxy_chat / proxy_chat_stream()  reqwest 转发到上游 LLM
     ├─ 非流式: 返回完整 JSON, 解析 usage
     └─ 流式: SSE 字节流透传, 后台轮询补录差额 (最多 300s)
 9. usage_tracker.record() ×2  分别记录 user_key 和 provider_key 用量
10. [异步] detect_anomalies_batch()  3 条规则检测 → 写入 alerts
```

---

## 八、安全架构

| 层面 | 实现方案 |
|------|---------|
| Provider Key 存储 | 信封加密 (AES-256-GCM KEK + DEK)，支持密钥轮换 |
| User Key 存储 | SHA-256 哈希，数据库仅存哈希值 |
| Key 比较 | `constant_time_eq` 常量时间比较，防时序攻击 |
| Admin 认证 | Bearer Token + 暴力破解锁 (5次失败/IP → 锁定 60s) |
| SQL 注入防护 | 全参数化查询 + 分区名白名单校验 |
| XSS 防护 | CSP 头 + innerHTML 统一转义 |
| CSRF 防护 | 未配置 CORS 时仅同源访问 |
| 信息泄露 | 代理错误脱敏，Provider 名称不暴露给客户端 |
| 请求体限制 | 10MB |
| 安全响应头 | X-Content-Type-Options, X-Frame-Options, X-XSS-Protection, Referrer-Policy, CSP |
| 优雅关闭 | shutdown_timeout(30s) + SIGTERM/SIGINT 信号监听 |

---

## 九、缓存策略（三层）

```
              内存 DashMap (L1)
                   ↓ miss
               Redis (L2)
                   ↓ miss
              PostgreSQL (L3)
```

| 缓存项 | 存储位置 | TTL | 说明 |
|--------|---------|-----|------|
| Provider Key | DashMap + Redis | 600s | 减少 DB 查询 |
| User Key 认证 | Redis | 300s | SHA-256 哈希缓存 |
| RPM 计数器 | DashMap | 每分钟重置 | 原子操作，无锁 |
| 日配额 | Redis | 至当天结束 | 原子 incr |
| 月配额 | Redis | 至当月结束 | 原子 incr |
| 限速窗口 | Redis + DashMap | 60-120s | Lua 原子滑动窗口 |
| 统计快照 | Redis | 30s | 用量缓存 |

> Redis 为**可选依赖**，连接失败时自动降级为 DashMap + DB 直查，服务不中断。

---

## 十、支持的 LLM Provider

| Provider | 标识符/别名 | 默认 Base URL |
|----------|------------|--------------|
| OpenAI | `openai` | `https://api.openai.com/v1` |
| DeepSeek | `deepseek` | `https://api.deepseek.com/v1` |
| 智谱 AI | `zhipu` / `glm` | `https://open.bigmodel.cn/api/paas/v4` |
| Moonshot | `moonshot` | `https://api.moonshot.cn/v1` |
| 通义千问 | `qwen` / `tongyi` | `https://dashscope.aliyuncs.com/compatible-mode/v1` |
| Claude | `claude` / `anthropic` | `https://api.anthropic.com/v1` |
| 自定义 | 任意标识符 | `https://api.{provider}.com/v1` (回退) |

---

## 十一、定时任务

| 任务 | 间隔 | 说明 |
|------|------|------|
| Provider Key 健康检查 | 5 分钟 | 探测 `/models` 端点，3 次连续失败自动禁用 |
| 健康恢复检查 | 5 分钟 | 对已禁用的 Key 重试，2 次连续成功自动恢复 |
| 小时用量聚合 | 60 分钟 | `usage_records` → `key_usage_hourly` |
| 异常检测 | 60 秒 | 批量检测所有活跃 Key（3 条规则） |
| 限速器清理 | 5 分钟 | 清理过期滑动窗口 |
| 分区自动创建 | 启动时 | 确保当前月及未来 3 个月的分区存在 |

### 异常检测规则

1. **RPM 飙升** — 1 分钟内请求数超过历史均值 3 倍标准差
2. **高错误率** — 1 分钟内错误率超过 50%
3. **延迟尖峰** — 平均延迟超过历史均值 2 倍标准差

---

## 十二、部署架构

```
┌─────────────┐     ┌─────────────────┐     ┌──────────────────────┐
│  终端用户    │────▶│  SuFlow API      │────▶│  OpenAI / DeepSeek   │
│  (OpenAI SDK)│     │  (Rust Binary)   │     │  智谱 / Moonshot ... │
└─────────────┘     │  :8080           │     └──────────────────────┘
                    │                  │
                    │  ┌────────────┐  │
                    │  │ PostgreSQL │  │
                    │  └────────────┘  │
                    │  ┌────────────┐  │
                    │  │ Redis (可选)│  │
                    │  └────────────┘  │
                    └─────────────────┘
```

- **单二进制部署**，无需外部运行时
- PostgreSQL 为必需依赖，Redis 为可选
- 构建产物: `cargo build --release` → 单个可执行文件
- 管理后台: 访问 `http://host:8080/admin`
