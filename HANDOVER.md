# SuFlow API 项目交接文档

> 版本：0.2.0 | 最后更新：2026-06-13

---

## 一、项目概述

**SuFlow API** 是一个 LLM API Key 中继/分发平台，核心功能是将多个 LLM Provider（OpenAI、DeepSeek、智谱、Moonshot、通义千问、Claude 等）的 API Key 统一管理，通过智能调度分配给终端用户使用，对外暴露 OpenAI 兼容接口。

### 核心价值

- **Key 池化管理**：多个 Provider Key 组成资源池，按 RPM 利用率智能选择
- **双层 Key 体系**：Provider Key（上游真实密钥）+ User Key（分发给用户的访问凭证）
- **OpenAI 兼容**：终端用户无需修改代码，只需替换 Base URL 和 API Key
- **流式透传**：完整支持 SSE 流式响应，低延迟代理
- **安全管控**：信封加密、哈希存储、速率限制、异常检测、审计日志

---

## 二、技术栈

| 层级 | 技术 | 版本 |
|------|------|------|
| 语言 | Rust | 2021 Edition |
| Web 框架 | Actix-web | 4.x |
| 异步运行时 | Tokio | 1.x |
| 数据库 | PostgreSQL | 17+ |
| 数据库驱动 | SQLx | 0.8 (runtime-tokio + tls-rustls) |
| HTTP 客户端 | Reqwest | 0.12 (json + stream) |
| 加密 | AES-256-GCM + HKDF-SHA256 | aes-gcm 0.10, hkdf 0.12 |
| 并发容器 | DashMap | 6.x |
| 日志 | tracing + tracing-subscriber | 0.1 / 0.3 |
| 前端 | 原生 HTML/CSS/JS（单文件 admin.html） | — |

---

## 三、项目结构

```
suflow-api/
├── Cargo.toml                  # 项目清单和依赖
├── .env                        # 运行时配置（不提交到 Git）
├── .env.example                # 配置模板
├── .gitignore                  # Git 忽略规则
├── admin.html                  # 管理后台单页应用
├── migrations/                 # 数据库迁移脚本
│   ├── 001_init.sql            # 初始表结构
│   ├── 002_add_expires_at.sql  # Key 过期时间字段
│   ├── 003_envelope_encryption.sql  # 信封加密字段
│   └── 004_user_key_hash.sql   # User Key 哈希存储
├── src/
│   ├── main.rs                 # 入口：服务启动、路由注册、定时任务
│   ├── config.rs               # 环境变量配置加载与校验
│   ├── crypto.rs               # 信封加密（HKDF-SHA256 + AES-256-GCM）
│   ├── models.rs               # 数据模型、序列化、工具函数
│   ├── middleware.rs            # Admin 认证、User Key 认证、请求 ID
│   ├── key_pool.rs             # Provider Key 池管理（缓存 + 智能选择）
│   ├── user_key.rs             # User Key 管理（SHA-256 哈希 + 权限校验）
│   ├── proxy.rs                # 上游代理（流式/非流式）
│   ├── provider_registry.rs    # Provider 注册表（名称、Base URL、验证）
│   ├── health_check.rs         # Provider Key 健康检查（自动禁用/恢复）
│   ├── rate_limiter.rs         # IP 级速率限制（滑动窗口 + 定时清理）
│   ├── usage_tracker.rs        # 用量追踪、小时聚合、异常检测
│   └── handlers/               # HTTP 请求处理器
│       ├── mod.rs              # 模块导出
│       ├── admin.rs            # Admin API（Provider Key CRUD、健康状态、加密管理）
│       ├── chat.rs             # Chat Completions 代理入口
│       ├── user_key.rs         # User Key CRUD
│       └── usage.rs            # 用量查询、告警管理
└── target/                     # 编译产物（不提交）
```

---

## 四、数据库设计

### 4.1 表结构

| 表名 | 用途 | 关键字段 |
|------|------|---------|
| `provider_keys` | 上游 LLM Provider 的真实 API Key | id, provider, key(加密), base_url, label, enabled, rpm_limit, tpm_limit |
| `user_keys` | 分发给终端用户的访问凭证 | id, key(SHA-256哈希), label, enabled, allowed_providers, daily/monthly_token_limit, expires_at |
| `usage_records` | 每次请求的用量记录（按月分区） | id, timestamp, key_id, is_user_key, provider, model, tokens, latency_ms, is_error |
| `anomaly_alerts` | 异常告警（去重） | id, key_id, rule, severity, message, detected_at, acknowledged |
| `key_usage_hourly` | 小时聚合统计 | key_id, hour, is_user_key, provider, model, request_count, total_tokens, error_count, avg_latency_ms |

### 4.2 分区策略

`usage_records` 按 `timestamp` 范围分区（每月一个分区），启动时自动创建当前月和未来 3 个月的分区。分区名通过白名单校验防止 SQL 注入。

### 4.3 索引

- `provider_keys`: idx by provider, enabled
- `user_keys`: idx by key (UNIQUE), enabled
- `usage_records`: idx by key_id, timestamp DESC, provider, is_error (partial)
- `anomaly_alerts`: idx by key_id (WHERE acknowledged=false), detected_at DESC, dedup UNIQUE (key_id, rule WHERE acknowledged=false)
- `key_usage_hourly`: PK (key_id, hour, model), idx by hour DESC

---

## 五、核心流程

### 5.1 请求处理流程

```
用户请求 → /v1/chat/completions
  │
  ├─ 1. User Key 认证（SHA-256 哈希 + constant_time_eq）
  ├─ 2. Provider 权限校验（allowed_providers 白名单，空=拒绝）
  ├─ 3. IP 速率限制（120 RPM/Key，滑动窗口）
  ├─ 4. Key 池选择（缓存 + RPM 利用率加权随机）
  ├─ 5. 代理到上游 LLM Provider
  │     ├─ 流式：SSE 透传 + 用量估算
  │     └─ 非流式：JSON 转发 + 精确用量
  ├─ 6. 用量记录（usage_records）
  ├─ 7. 速率计数器更新
  └─ 8. 返回响应（错误消息脱敏）
```

### 5.2 Key 选择算法

1. 从 DashMap 缓存中获取指定 Provider 的所有启用 Key
2. 过滤掉当前 RPM ≥ rpm_limit 的满载 Key
3. 若全部满载，返回 429 Too Many Requests
4. 按 `(1 - current_rpm / rpm_limit)` 加权随机选择
5. 缓存未命中时回退到数据库查询

### 5.3 信封加密方案

```
ENCRYPTION_KEY (旧) ──→ AES-256-GCM 直接加密（向后兼容解密）
MASTER_KEY (新) ──→ HKDF-SHA256(info="suflow-api-kek-v1") ──→ KEK
                                                              │
Provider Key ──→ 随机 DEK ──→ AES-256-GCM(DEK, plaintext) ──→ 密文
                           └─→ KEK 加密 DEK ──→ 加密后的 DEK
                                                              │
存储: { "ciphertext": "base64...", "encrypted_dek": "base64...", "nonce": "base64...", "version": 2 }
```

### 5.4 健康检查机制

- 每 5 分钟对启用的 Provider Key 发送轻量级探测请求
- 连续失败 3 次自动禁用 Key
- 被禁用的 Key 每 5 分钟重试一次
- 连续成功 2 次自动恢复 Key

---

## 六、API 接口清单

### 6.1 Chat API

| 方法 | 路径 | 认证 | 说明 |
|------|------|------|------|
| POST | `/v1/chat/completions` | User Key (Bearer) | OpenAI 兼容接口，支持流式/非流式 |

请求体支持字段：`model`, `messages`, `stream`, `temperature`, `max_tokens`, `top_p`, `stop`, `n`, `response_format`, `provider`

### 6.2 Admin API（v1 路径 + 旧路径兼容）

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/v1/admin/keys` | 列出所有 Provider Key |
| POST | `/api/v1/admin/keys` | 添加 Provider Key |
| PATCH | `/api/v1/admin/keys/{id}` | 更新 Provider Key |
| DELETE | `/api/v1/admin/keys/{id}` | 删除 Provider Key |
| GET | `/api/v1/admin/user-keys` | 列出所有 User Key |
| POST | `/api/v1/admin/user-keys` | 创建 User Key |
| PATCH | `/api/v1/admin/user-keys/{id}` | 更新 User Key |
| DELETE | `/api/v1/admin/user-keys/{id}` | 删除 User Key |
| GET | `/api/v1/admin/usage` | 用量汇总报告 |
| GET | `/api/v1/admin/usage/{key_id}` | 单 Key 用量 |
| GET | `/api/v1/admin/usage/{key_id}/records` | 单 Key 用量明细 |
| GET | `/api/v1/admin/alerts` | 活跃告警列表 |
| GET | `/api/v1/admin/alerts/{key_id}` | 单 Key 告警 |
| POST | `/api/v1/admin/alerts/{key_id}/{idx}` | 确认告警 |
| GET | `/api/v1/admin/health` | 系统健康状态 |
| GET | `/api/v1/admin/encryption` | 加密状态 |
| POST | `/api/v1/admin/encryption/migrate` | 加密迁移 |

### 6.3 公开端点

| 方法 | 路径 | 认证 | 说明 |
|------|------|------|------|
| GET | `/health` | 无 | 健康检查（返回 "OK"） |
| GET | `/metrics` | Admin Key | Prometheus 格式指标 |
| GET | `/admin` | 无 | 管理后台页面 |

---

## 七、环境变量配置

| 变量 | 必填 | 默认值 | 说明 |
|------|------|--------|------|
| `SERVER_HOST` | 否 | `0.0.0.0` | 监听地址 |
| `SERVER_PORT` | 否 | `9876` | 监听端口 |
| `SERVER_WORKERS` | 否 | `4` | Actix worker 线程数 |
| `ADMIN_API_KEY` | 是 | — | Admin 认证密钥（≥16字符，强随机） |
| `DATABASE_URL` | 是 | — | PostgreSQL 连接串（推荐 sslmode=require） |
| `RUST_LOG` | 否 | `info` | 日志级别 |
| `REQUEST_TIMEOUT` | 否 | `120` | 上游请求超时（秒） |
| `CONNECT_TIMEOUT` | 否 | `10` | 上游连接超时（秒） |
| `DEFAULT_RATE_LIMIT_RPM` | 否 | `60` | 默认 RPM 限制 |
| `DEFAULT_RATE_LIMIT_TPM` | 否 | `100000` | 默认 TPM 限制 |
| `CORS_ALLOWED_ORIGINS` | 否 | 空（同源） | 允许的跨域来源（逗号分隔） |
| `ENCRYPTION_KEY` | 是 | — | Provider Key 加密密钥（≥32字符） |
| `MASTER_KEY` | 否 | 回退到 ENCRYPTION_KEY | 信封加密主密钥（推荐生产使用） |
| `DB_MAX_CONNECTIONS` | 否 | `20` | 数据库连接池大小 |

---

## 八、安全架构

### 8.1 认证

| 认证类型 | 算法 | 存储 | 比较方式 |
|----------|------|------|---------|
| Admin Key | 明文（环境变量） | 内存 | constant_time_eq |
| User Key | SHA-256 哈希 | 数据库 | constant_time_eq |
| Provider Key | AES-256-GCM 信封加密 | 数据库 | 解密后使用 |

### 8.2 防护措施

| 防护 | 实现 |
|------|------|
| 暴力破解防护 | Admin: 5次失败/IP锁定60s；User Key: 120 RPM/IP 限制 |
| SQL 注入 | 全部使用参数化查询；分区名白名单校验 |
| XSS | CSP 头 + innerHTML 统一 esc() 转义 |
| 信息泄露 | 代理错误脱敏；Provider 名称不暴露；metrics 需认证 |
| CSRF | Same-Origin CORS 策略 |
| 请求体限制 | 10MB |
| 安全响应头 | X-Content-Type-Options, X-Frame-Options, X-XSS-Protection, Referrer-Policy, CSP |
| 凭证保护 | .gitignore 排除 .env；启动时强度校验 |

### 8.3 已知限制

| 限制 | 风险等级 | 说明 |
|------|---------|------|
| 无 HTTPS/TLS | 部署层 | 需反向代理（Nginx/Caddy）终止 TLS |
| CSP 含 unsafe-inline | 后续迭代 | admin.html 内联脚本需迁移到 nonce 方案 |
| 单 Admin Key 全权限 | 后续迭代 | 无 RBAC，所有 Admin 操作共享一个 Key |
| quota_exposed 消息含 remaining | 低 | 返回剩余配额数值，不暴露总量 |

---

## 九、定时任务

| 任务 | 间隔 | 说明 |
|------|------|------|
| Provider Key 健康检查 | 5 分钟 | 探测上游可用性，自动禁用/恢复 |
| 小时聚合 | 60 分钟 | 将 usage_records 聚合到 key_usage_hourly |
| 异常检测 | 60 秒 | 批量检测所有活跃 Key 的异常行为 |
| RateLimiter 清理 | 5 分钟 | 清理过期的速率限制窗口 |
| 分区自动创建 | 启动时 | 确保当前月和未来 3 个月的分区存在 |

---

## 十、部署指南

### 10.1 前置依赖

- Rust 1.75+（含 cargo）
- PostgreSQL 14+（推荐 17）
- 4 核 CPU / 2GB RAM 最低配置

### 10.2 数据库初始化

```sql
-- 创建数据库用户和数据库
CREATE USER suflow WITH PASSWORD 'your-strong-password';
CREATE DATABASE suflow_api OWNER suflow;

-- 授权
GRANT ALL PRIVILEGES ON DATABASE suflow_api TO suflow;
```

### 10.3 编译与运行

```bash
# 克隆项目
git clone https://github.com/your-org/suflow-api.git
cd suflow-api

# 复制配置文件
cp .env.example .env
# 编辑 .env，填入真实配置

# 编译 Release 版本
cargo build --release

# 运行
./target/release/suflow-api
```

### 10.4 生产部署建议

```nginx
# Nginx 反向代理配置示例
server {
    listen 443 ssl http2;
    server_name api.yourdomain.com;

    ssl_certificate     /etc/ssl/certs/your-cert.pem;
    ssl_certificate_key /etc/ssl/private/your-key.pem;

    # 安全头
    add_header Strict-Transport-Security "max-age=31536000; includeSubDomains" always;

    location / {
        proxy_pass http://127.0.0.1:9876;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;

        # SSE 流式支持
        proxy_buffering off;
        proxy_cache off;
        proxy_read_timeout 300s;
    }
}
```

### 10.5 Systemd 服务

```ini
[Unit]
Description=SuFlow API Server
After=network.target postgresql.service

[Service]
Type=simple
User=suflow
WorkingDirectory=/opt/suflow-api
ExecStart=/opt/suflow-api/suflow-api
Restart=always
RestartSec=5
EnvironmentFile=/opt/suflow-api/.env

[Install]
WantedBy=multi-user.target
```

---

## 十一、运维手册

### 11.1 日常运维

| 操作 | 方法 |
|------|------|
| 查看服务状态 | `curl http://localhost:9876/health` |
| 查看系统指标 | `curl -H "Authorization: Bearer $ADMIN_KEY" http://localhost:9876/metrics` |
| 查看日志 | `journalctl -u suflow-api -f` |
| 重启服务 | `systemctl restart suflow-api` |

### 11.2 密钥轮换

1. **Admin Key 轮换**：修改 .env 中 `ADMIN_API_KEY`，重启服务
2. **ENCRYPTION_KEY 轮换**：
   - 修改 .env 中 `ENCRYPTION_KEY`
   - 调用 `POST /api/v1/admin/encryption/migrate` 重新加密所有 Provider Key
3. **MASTER_KEY 轮换**：
   - 修改 .env 中 `MASTER_KEY`
   - 调用迁移接口重新加密
4. **User Key 轮换**：通过 Admin API 删除旧 Key、创建新 Key

### 11.3 数据库维护

```sql
-- 清理 90 天前的用量记录
DELETE FROM usage_records WHERE timestamp < now() - INTERVAL '90 days';

-- 手动创建分区（如需提前创建）
CREATE TABLE IF NOT EXISTS usage_records_2026_07 PARTITION OF usage_records
    FOR VALUES FROM ('2026-07-01') TO ('2026-08-01');

-- 查看当前分区
SELECT inhrelid::regclass FROM pg_inherits
    WHERE inhparent = 'usage_records'::regclass;
```

### 11.4 故障排查

| 现象 | 可能原因 | 排查方法 |
|------|---------|---------|
| 429 Too Many Requests | Key 满载 | 检查 /metrics 中 RPM；添加更多 Provider Key |
| 502 Upstream Error | 上游不可达 | 检查 Provider Key 健康状态；检查网络连通性 |
| 登录失败 | Admin Key 错误 | 检查 .env 中 ADMIN_API_KEY；检查浏览器控制台 |
| 数据库连接失败 | 连接串错误/PG 未启动 | 检查 DATABASE_URL；检查 PostgreSQL 服务状态 |
| 流式响应中断 | 网络超时 | 检查 REQUEST_TIMEOUT；检查 Nginx proxy_read_timeout |

---

## 十二、支持的 Provider

| Provider | 标识符 | 默认 Base URL |
|----------|--------|--------------|
| OpenAI | `openai` | https://api.openai.com/v1 |
| DeepSeek | `deepseek` | https://api.deepseek.com/v1 |
| 智谱 AI | `zhipu` / `glm` | https://open.bigmodel.cn/api/paas/v4 |
| Moonshot | `moonshot` | https://api.moonshot.cn/v1 |
| 通义千问 | `qwen` / `tongyi` | https://dashscope.aliyuncs.com/compatible-mode/v1 |
| Claude | `claude` / `anthropic` | https://api.anthropic.com/v1 |

未知 Provider 会使用回退 URL：`https://api.{provider}.com/v1`，同时记录警告日志。

---

## 十三、测试

当前测试覆盖仅 `crypto` 模块。运行方式：

```bash
cargo test
```

### 建议补充的测试

| 模块 | 测试类型 | 优先级 |
|------|---------|--------|
| key_pool | 单元测试（Key 选择算法、缓存逻辑） | 高 |
| user_key | 单元测试（权限校验、哈希验证） | 高 |
| proxy | 集成测试（流式/非流式代理） | 高 |
| rate_limiter | 单元测试（滑动窗口、清理逻辑） | 中 |
| middleware | 单元测试（认证逻辑） | 中 |
| handlers | 集成测试（API 端点） | 中 |

---

## 十四、版本历史

| 版本 | 日期 | 主要变更 |
|------|------|---------|
| 0.1.0 | 2026-06-13 | 初始版本：基础代理、Key 管理、Admin UI |
| 0.2.0 | 2026-06-13 | 安全加固：信封加密、哈希存储、速率限制、异常检测、CORS 修正、错误脱敏、metrics 认证、Provider 注册表、API 版本号、X-Request-ID、健康检查自动恢复、Key 缓存、N+1 优化 |

---

## 十五、待办事项

| 优先级 | 事项 | 说明 |
|--------|------|------|
| P0 | 补充单元测试和集成测试 | 当前仅 crypto 模块有测试 |
| P0 | 生产环境部署 HTTPS | 通过 Nginx/Caddy 终止 TLS |
| P1 | CSP nonce 迁移 | 移除 unsafe-inline，使用动态 nonce |
| P1 | RBAC 权限系统 | 多角色 Admin（只读/操作/超级管理） |
| P1 | 密钥轮换自动化 | 定期自动轮换 DEK，无需手动迁移 |
| P2 | Prometheus 集成 | 接入 Grafana 监控面板 |
| P2 | 请求追踪 | OpenTelemetry / Jaeger 分布式追踪 |
| P2 | 多租户 | 支持多个独立租户隔离 |
| P3 | API 文档 | OpenAPI/Swagger 规范 |
| P3 | CI/CD 流水线 | GitHub Actions 自动测试+构建+部署 |

---

## 十六、联系方式与资源

| 资源 | 地址 |
|------|------|
| 代码仓库 | https://github.com/your-org/suflow-api |
| Admin 后台 | http://localhost:9876/admin |
| API 端点 | http://localhost:9876/v1/chat/completions |
| 健康检查 | http://localhost:9876/health |
| 指标监控 | http://localhost:9876/metrics（需 Admin 认证） |

---

*本文档由 SuFlow API 项目自动生成，如有疑问请联系项目维护者。*
