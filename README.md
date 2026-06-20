<div align="center">

# 🌊 SuFlow API

### LLM API Key 中转分发平台

**双层 Key 架构 · 智能负载均衡 · OpenAI 兼容接口 · 流式透传**

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Actix-web](https://img.shields.io/badge/Actix--web-4-blue?logo=actix&logoColor=white)](https://actix.rs/)
[![PostgreSQL](https://img.shields.io/badge/PostgreSQL-14+-336791?logo=postgresql&logoColor=white)](https://www.postgresql.org/)
[![Redis](https://img.shields.io/badge/Redis-optional-DC382D?logo=redis&logoColor=white)](https://redis.io/)
[![Version](https://img.shields.io/badge/version-0.2.0-success)]()
[![License](https://img.shields.io/badge/license-MIT-green)]()

</div>

---

## ✨ 项目简介

**SuFlow API** 是一个纯 Rust 实现的 LLM API Key 中转/分发平台。管理员管理多个 LLM Provider 的真实 API Key（Provider Key），为每个用户生成虚拟访问凭证（User Key）并设置配额和权限。用户使用自己的 Key 调用 API，服务器自动选择最优的真实 Key 转发请求。

### 🎯 核心能力

| 能力 | 说明 |
|------|------|
| 🔑 **双层 Key 架构** | Provider Key（真实密钥）与 User Key（用户凭证）隔离，用户永远看不到真实密钥 |
| ⚖️ **智能负载均衡** | 按 RPM/TPM 利用率加权随机选择最优 Key，自动规避过载节点 |
| 🔌 **OpenAI 兼容** | 对外暴露 OpenAI 兼容接口，终端用户零迁移成本 |
| 🌊 **SSE 流式透传** | 完整支持 Server-Sent Events 流式响应，低延迟代理 |
| 🔒 **企业级安全** | AES-256-GCM 信封加密、SHA-256 哈希存储、常量时间比较防时序攻击 |
| 📊 **用量管控** | 日/月 Token 配额、RPM 限速、异常检测、小时聚合统计 |
| 🏥 **健康检查** | 5 分钟探测 Provider 可用性，3 次失败自动禁用，2 次成功自动恢复 |
| 🗄️ **三层缓存** | DashMap 内存 → Redis → PostgreSQL，Redis 不可用时自动降级 |

---

## 🏗️ 架构设计

```
┌──────────────┐      ┌──────────────────────────┐      ┌─────────────────────┐
│   终端用户    │      │      SuFlow API          │      │   LLM Providers     │
│  (OpenAI SDK) │─────▶│                          │─────▶│  OpenAI / DeepSeek  │
│              │      │  ┌────────────────────┐   │      │  智谱 / Moonshot    │
│  suflow-xxx  │      │  │  认证 + 配额检查    │   │      │  通义千问 / Claude  │
│  (User Key)  │      │  │  Provider 白名单    │   │      └─────────────────────┘
│              │      │  │  智能负载均衡       │   │
└──────────────┘      │  └────────────────────┘   │
                      │                           │
                      │  ┌─────────┐  ┌────────┐  │
                      │  │PostgreSQL│  │ Redis  │  │
                      │  └─────────┘  └────────┘  │
                      └──────────────────────────┘
```

### 请求处理链路

```
1. Bearer Token 提取        →  extract_bearer()
2. User Key 认证            →  SHA-256 哈希 + constant_time_eq
3. IP 级限速                →  120 RPM (Redis Lua → DashMap 回退)
4. User Key 级限速          →  滑动窗口
5. Provider 白名单检查       →  can_use_provider()
6. 日/月 Token 配额检查      →  Redis 原子计数 → DB 聚合
7. 智能选择 Provider Key    →  加权随机，选最小利用率
8. 代理转发                  →  reqwest (流式/非流式)
9. 用量双轨记录             →  user_key + provider_key
10. 异常检测                →  RPM飙升 / 高错误率 / 延迟尖峰
```

---

## 🚀 快速开始

### 环境要求

- **Rust** 1.75+ (2021 Edition)
- **PostgreSQL** 14+
- **Redis**（可选，不可用时自动降级为纯内存模式）

### 安装与运行

```bash
# 1. 克隆仓库
git clone https://github.com/linruoxi666/SuFlowAPI.git
cd SuFlowAPI

# 2. 配置环境变量
cp .env.example .env
# 编辑 .env，设置 ADMIN_API_KEY、DATABASE_URL、ENCRYPTION_KEY 等

# 3. 初始化数据库
psql $DATABASE_URL -f migrations/001_init.sql
psql $DATABASE_URL -f migrations/002_add_expires_at.sql
psql $DATABASE_URL -f migrations/003_envelope_encryption.sql
psql $DATABASE_URL -f migrations/004_user_key_hash.sql

# 4. 编译运行
cargo build --release
cargo run --release
```

服务启动后：
- **API 端口**：`http://localhost:9876`
- **管理后台**：`http://localhost:9876/admin`

---

## 📡 API 文档

### Chat Completions（用户侧）

OpenAI 兼容接口，用户使用管理员分发的 User Key 调用：

```bash
curl http://localhost:9876/v1/chat/completions \
  -H "Authorization: Bearer suflow-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "deepseek-chat",
    "messages": [{"role": "user", "content": "你好"}],
    "provider": "deepseek",
    "stream": false
  }'
```

> 支持 `stream: true` 开启 SSE 流式响应。

### Admin API（管理员侧）

<details>
<summary><b>📦 Provider Key 管理</b></summary>

```bash
ADMIN_KEY="your-admin-key"
BASE="http://localhost:9876"

# 添加 Provider Key
curl -X POST $BASE/api/v1/admin/keys \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"provider":"deepseek","key":"sk-xxx","label":"DeepSeek主号","rpm_limit":100}'

# 列出所有 Provider Key
curl $BASE/api/v1/admin/keys -H "Authorization: Bearer $ADMIN_KEY"

# 更新 Key
curl -X PATCH $BASE/api/v1/admin/keys/{id} \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"enabled":false}'

# 删除 Key
curl -X DELETE $BASE/api/v1/admin/keys/{id} -H "Authorization: Bearer $ADMIN_KEY"
```

</details>

<details>
<summary><b>👤 User Key 管理</b></summary>

```bash
# 创建 User Key
curl -X POST $BASE/api/v1/admin/user-keys \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "label": "小明",
    "allowed_providers": ["deepseek", "openai"],
    "daily_token_limit": 500000,
    "monthly_token_limit": 5000000
  }'

# 列出所有 User Key
curl $BASE/api/v1/admin/user-keys -H "Authorization: Bearer $ADMIN_KEY"

# 更新 / 删除
curl -X PATCH $BASE/api/v1/admin/user-keys/{id} \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H "Content-Type: application/json" -d '{"enabled":false}'

curl -X DELETE $BASE/api/v1/admin/user-keys/{id} -H "Authorization: Bearer $ADMIN_KEY"
```

</details>

<details>
<summary><b>📊 用量与告警</b></summary>

```bash
# 用量报告
curl $BASE/api/v1/admin/usage -H "Authorization: Bearer $ADMIN_KEY"

# 单 Key 用量
curl $BASE/api/v1/admin/usage/{key_id} -H "Authorization: Bearer $ADMIN_KEY"

# 最近请求记录
curl $BASE/api/v1/admin/usage/{key_id}/records -H "Authorization: Bearer $ADMIN_KEY"

# 活跃告警
curl $BASE/api/v1/admin/alerts -H "Authorization: Bearer $ADMIN_KEY"

# 确认告警
curl -X POST $BASE/api/v1/admin/alerts/{key_id}/{idx} -H "Authorization: Bearer $ADMIN_KEY"
```

</details>

<details>
<summary><b>🏥 系统接口</b></summary>

```bash
# 健康检查（无需认证）
curl $BASE/health

# 系统指标
curl $BASE/metrics -H "Authorization: Bearer $ADMIN_KEY"

# Provider Key 健康状态
curl $BASE/api/v1/admin/health -H "Authorization: Bearer $ADMIN_KEY"

# 加密状态
curl $BASE/api/v1/admin/encryption -H "Authorization: Bearer $ADMIN_KEY"
```

</details>

---

## 🔑 双层 Key 模型

| | Provider Key（真 Key） | User Key（用户 Key） |
|---|---|---|
| **谁管理** | 管理员 | 管理员 |
| **谁使用** | 服务器内部 | 最终用户 |
| **格式** | `sk-xxx` / `org-xxx` | `suflow-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx` |
| **存储方式** | AES-256-GCM 信封加密 | SHA-256 哈希（不可逆） |
| **配置项** | provider, rpm_limit, tpm_limit | allowed_providers, daily/monthly token limits |
| **状态监控** | 实时 RPM 利用率 | 实时日/月 Token 消耗 |

---

## 🤖 支持的 LLM Provider

| Provider | 标识符 / 别名 | 默认 Base URL |
|----------|-------------|--------------|
| OpenAI | `openai` | `https://api.openai.com/v1` |
| DeepSeek | `deepseek` | `https://api.deepseek.com/v1` |
| 智谱 AI | `zhipu` / `glm` | `https://open.bigmodel.cn/api/paas/v4` |
| Moonshot | `moonshot` | `https://api.moonshot.cn/v1` |
| 通义千问 | `qwen` / `tongyi` | `https://dashscope.aliyuncs.com/compatible-mode/v1` |
| Claude | `claude` / `anthropic` | `https://api.anthropic.com/v1` |
| 自定义 | 任意标识符 | `https://api.{provider}.com/v1`（回退） |

---

## 🛡️ 安全架构

| 安全层面 | 实现方案 |
|---------|---------|
| Provider Key 存储 | AES-256-GCM 信封加密（KEK + DEK），支持密钥轮换 |
| User Key 存储 | SHA-256 哈希，数据库仅存哈希值 |
| Key 比较 | `constant_time_eq` 常量时间比较，防时序攻击 |
| Admin 认证 | Bearer Token + 暴力破解锁（5 次失败/IP → 锁定 60s） |
| SQL 注入防护 | 全参数化查询 + 分区名白名单校验 |
| XSS 防护 | CSP 头 + innerHTML 统一转义 |
| 信息泄露 | 代理错误脱敏，Provider 名称不暴露给客户端 |
| 安全响应头 | X-Content-Type-Options, X-Frame-Options, X-XSS-Protection, Referrer-Policy, CSP |
| 优雅关闭 | SIGTERM/SIGINT 信号监听 + 30s timeout |

---

## 🗄️ 缓存策略

```
              内存 DashMap (L1)
                   ↓ miss
               Redis (L2)
                   ↓ miss
              PostgreSQL (L3)
```

| 缓存项 | 存储位置 | TTL |
|--------|---------|-----|
| Provider Key | DashMap + Redis | 600s |
| User Key 认证 | Redis | 300s |
| RPM 计数器 | DashMap | 每分钟重置 |
| 日/月配额 | Redis | 至当天/当月结束 |
| 限速窗口 | Redis + DashMap | 60-120s |
| 统计快照 | Redis | 30s |

> Redis 为**可选依赖**，连接失败时自动降级为 DashMap + DB 直查，服务不中断。

---

## ⏱️ 定时任务

| 任务 | 间隔 | 说明 |
|------|------|------|
| Provider Key 健康检查 | 5 分钟 | 探测 `/models` 端点，3 次连续失败自动禁用 |
| 健康恢复检查 | 5 分钟 | 对已禁用的 Key 重试，2 次连续成功自动恢复 |
| 小时用量聚合 | 60 分钟 | `usage_records` → `key_usage_hourly` |
| 异常检测 | 60 秒 | 批量检测所有活跃 Key |
| 限速器清理 | 5 分钟 | 清理过期滑动窗口 |
| 分区自动创建 | 启动时 | 确保当前月及未来 3 个月的分区存在 |

### 异常检测规则

- **RPM 飙升** — 1 分钟内请求数超过历史均值 3 倍标准差
- **高错误率** — 1 分钟内错误率超过 50%
- **延迟尖峰** — 平均延迟超过历史均值 2 倍标准差

---

## 📁 项目结构

```
SuFlowAPI/
├── Cargo.toml                  # Rust 项目配置与依赖
├── Cargo.lock                  # 依赖锁定文件
├── .env.example                # 环境变量模板
├── .gitignore
├── admin.html                  # 管理后台单页应用
├── migrations/                 # 数据库迁移脚本
│   ├── 001_init.sql            # 初始表结构 (5 张表)
│   ├── 002_add_expires_at.sql  # Key 过期时间字段
│   ├── 003_envelope_encryption.sql  # 信封加密字段
│   └── 004_user_key_hash.sql   # User Key 哈希字段
└── src/
    ├── main.rs                 # 入口: 启动/路由/定时任务/优雅关闭
    ├── config.rs               # 环境变量配置加载与校验
    ├── models.rs               # 全部数据结构与错误类型
    ├── crypto.rs               # 信封加密引擎 (AES-256-GCM + HKDF)
    ├── middleware.rs           # Admin 认证中间件 + RequestId
    ├── key_pool.rs             # Provider Key 池 + 智能选择
    ├── user_key.rs             # User Key 池 + 认证 + 配额
    ├── proxy.rs                # 上游 HTTP 代理 (流式/非流式)
    ├── provider_registry.rs    # Provider 注册表
    ├── health_check.rs         # Provider Key 健康检查
    ├── rate_limiter.rs         # 滑动窗口限速器
    ├── redis.rs                # Redis 缓存管理器
    ├── usage_tracker.rs        # 用量追踪 + 小时聚合 + 异常检测
    └── handlers/
        ├── mod.rs
        ├── chat.rs             # POST /v1/chat/completions
        ├── admin.rs            # Provider Key CRUD + 加密管理
        ├── user_key.rs         # User Key CRUD
        └── usage.rs            # 用量查询 + 告警管理
```

---

## ⚙️ 配置说明

| 环境变量 | 必填 | 默认值 | 说明 |
|---------|------|--------|------|
| `ADMIN_API_KEY` | ✅ | — | 管理员密钥（≥16 字符） |
| `DATABASE_URL` | ✅ | — | PostgreSQL 连接字符串 |
| `ENCRYPTION_KEY` | ✅ | — | 加密密钥（≥32 字符） |
| `MASTER_KEY` | ❌ | 回退到 ENCRYPTION_KEY | 信封加密主密钥 |
| `SERVER_HOST` | ❌ | `0.0.0.0` | 监听地址 |
| `SERVER_PORT` | ❌ | `9876` | 监听端口 |
| `SERVER_WORKERS` | ❌ | `4` | Actix 工作线程数 |
| `REDIS_URL` | ❌ | — | Redis 连接（可选） |
| `REQUEST_TIMEOUT` | ❌ | `120` | 上游请求超时（秒） |
| `DEFAULT_RATE_LIMIT_RPM` | ❌ | `60` | 默认 RPM 限制 |
| `CORS_ALLOWED_ORIGINS` | ❌ | 空（同源） | 允许的跨域来源 |

---

## 🧰 技术栈

| 层级 | 技术 | 版本 |
|------|------|------|
| 语言 | Rust | 2021 Edition |
| Web 框架 | Actix-web | 4.x |
| 异步运行时 | Tokio | 1.x |
| 数据库 | PostgreSQL | 14+ |
| 数据库驱动 | SQLx | 0.8 |
| 缓存 | Redis（可选） | — |
| HTTP 客户端 | Reqwest | 0.12 |
| 加密 | AES-256-GCM + HKDF-SHA256 | — |
| 并发容器 | DashMap | 6.x |
| 序列化 | Serde + serde_json | 1 |
| 日志 | tracing + tracing-subscriber | 0.1 / 0.3 |

---

## 📄 License

本项目基于 [MIT License](LICENSE) 开源。

---

<div align="center">

**Made with 🦀 Rust by [Sylvara-Lin](https://github.com/Sylvara-Lin)**

⭐ 如果这个项目对你有帮助，请给个 Star！

</div>
