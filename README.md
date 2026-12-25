# Siltbed (`silt`)

> **Status: Pre-alpha，正在做 Phase 1A，还不能日常使用。**
>
> 已有：真相库与索引库（写入、检索、硬删除、备份与恢复）、三家日志解析器、T3 Code 作者判定，都是库代码，正在逐个审查。  
> 还没有：守护进程的采集与写入、5 个 MCP 工具、Hook、审批等 CLI 命令。目前 `silt` 只有 `daemon`（仅 `/v1/hello`）、`mcp`（空工具列表）和只读的 `doctor`。  
> 进度见 [docs/PHASE_1A_PLAN.md](docs/PHASE_1A_PLAN.md) 第 1 节。

**Siltbed** 是一个面向多 AI Coding Agent 交错对话与主控调度场景的 **Local-first 个人统一记忆系统**。  
它以纯 Rust 单二进制 `silt` 交付，用不可变规范化对话归档（**L1**）承载真相源，用结构化、可版本演进、带信任门控的精炼记忆（**L2**）承载长期认知，并通过 5 工具极简 MCP 与生命周期 Hook 接入 Claude Code、Codex、Antigravity 等各类 Agent 入口。

## 核心设计原则

- **双层与非对称权限**：MCP 对 L1 规范化对话归档严格只读，仅可写 L2 精炼记忆；且“写入即时可搜（`recall`）”与“自动注入会话上下文（`bootstrap`）”严格分离，抵御跨 Agent 持久提示注入。
- **单二进制与单写者**：Rust 单二进制 `silt` 同时提供 `daemon`、`mcp`、`doctor` 等子命令；由 `silt daemon`（`memoryd`）独占 SQLite 写权，通过 UDS 上的 `/v1/*` RPC 服务 `silt mcp`、CLI、Hook 与未来的 Rust + Tauri 桌面客户端。
- **双库分离**：`store.db`（真相库，开启 `WAL` + `synchronous=FULL` + `secure_delete=ON`）与 `index.db`（纯本地可删可重建的衍生索引库，绝不上云；所有召回结果均回查 `store.db`）。
- **Local-first，可选 E2EE 多端同步**：不配置云端即纯本机离线可用；Phase 2 起支持自托管 Cloudflare（Worker + D1/R2）客户端 AES-256-GCM 端到端加密增量同步。
- **评测驱动、克制演进**：先做高质量离线 CJK/代码词法 FTS5 + 调用方双语改写，再由真实基准集（Recall@5 / focus / noise / abstention / false-abstention）驱动向量 Hybrid、Rerank 与可选图扩展。

## 目录结构

```text
Siltbed/
├── Cargo.toml
├── rust-toolchain.toml
├── deny.toml
├── apps/
│   └── silt/                 # 唯一二进制入口 `silt`
├── crates/
│   ├── siltbed-core/         # 无 I/O 领域模型、信任门控、CJK 预算器
│   ├── siltbed-adapters/     # Claude Code / Codex / Antigravity 日志解析、T3 作者判定
│   ├── siltbed-embed/        # 可选的本地向量模型与下载（默认不启用，无数据库依赖）
│   ├── siltbed-store/        # SQLite >= 3.51.3 迁移、store.db / index.db 存取
│   ├── siltbed-rpc/          # /v1 路径、错误码与 UDS 连接
│   ├── siltbed-api/          # AgentApi 客户端
│   ├── siltbed-human-api/    # HumanApi 客户端（MCP 不可依赖）
│   ├── siltbed-daemon/       # memoryd 单写守护进程（flock / peer_cred / axum UDS）
│   └── siltbed-mcp/          # rmcp stdio 服务端（仅依赖 AgentApi）
├── docs/
│   ├── ARCHITECTURE.md       # 总体架构与模块边界
│   ├── STORAGE.md            # store.db & index.db Schema 与事务不变量
│   ├── MCP.md                # 5 工具契约、预算与 Hook 协议
│   ├── THREAT_MODEL.md       # 信任门控、防注入、外发策略与威胁边界
│   ├── ROADMAP.md            # Phase 0 实测清单与 1A/1B/2/3 路线图
│   ├── PHASE_1A_PLAN.md      # Phase 1A 里程碑、进度、设计决策与验收
│   ├── VENDOR_FORMATS.md     # 三家日志格式与作者判定的实测规范
│   ├── PRIOR_ART.md          # 先行研究对照与 Clean-Room 合规声明
│   └── adr/                  # 架构决策记录（ADR-0001 ~ ADR-0005）
├── evals/                    # 评测规范（真实查询仅存于 ~/.siltbed/evals/）
└── fixtures/                 # 手工合成测试样本（禁止提交真实对话日志）
```

## 快速构建与校验

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 查看二进制版本与只读诊断
cargo run -p siltbed -- --version
cargo run -p siltbed -- doctor
```

> 默认数据目录为 `~/.siltbed/`，可通过环境变量 `SILTBED_HOME` 覆盖。所有自动化测试强制使用隔离临时目录，绝不读写你的真实 `~/.siltbed/` 或厂商日志目录。

## 文档导航

- 总体架构：[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- 数据库与不变量：[docs/STORAGE.md](docs/STORAGE.md)
- MCP 与 Hook 契约：[docs/MCP.md](docs/MCP.md)
- 安全与威胁模型：[docs/THREAT_MODEL.md](docs/THREAT_MODEL.md)
- Phase 0 实测清单与路线图：[docs/ROADMAP.md](docs/ROADMAP.md)
- Phase 1A 实施方案与进度：[docs/PHASE_1A_PLAN.md](docs/PHASE_1A_PLAN.md)
- 厂商日志格式与作者判定：[docs/VENDOR_FORMATS.md](docs/VENDOR_FORMATS.md)
- 先行项目对照与合规声明：[docs/PRIOR_ART.md](docs/PRIOR_ART.md)

## 开源许可

本项目采用 **`MIT OR Apache-2.0`** 双许可，详见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。欢迎通过 [CONTRIBUTING.md](CONTRIBUTING.md) 贡献新 Agent 适配器与改进。
