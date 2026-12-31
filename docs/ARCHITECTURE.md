# Siltbed 架构设计文档

> 状态：三方评审定稿（Gemini Neon xhigh · Claude Opus 5.6 xhigh · GPT-6.3 Astra xhigh），已吸收 Engram 生态、OpenViking 与 MemoDock 行业调研结论。  
> 本文档冻结系统总体架构与不变量；凡标注「待 Phase 0 实测」的参数与规则，在实测验证前不得写死。

---

## 1. 背景与设计目标

用户在 Claude Code、Codex、Antigravity 等多个 AI Coding Agent 入口（以及 T3 Code 等跨厂商主控编排工具）之间交错工作，导致对话记录与长期记忆割裂。Siltbed 的目标是构建一个 **Local-first、单二进制、开源可扩展** 的个人统一记忆底座：

1. **双层分离**：
   - **L1（规范化对话归档）**：不可变事件流真相源，对 MCP **严格只读**。
   - **L2（精炼记忆）**：结构化、不可变版本链、双时间、带信任门控的长期知识库，对 MCP **受控可读写**。
2. **数据主权与防污染**：写入即时可搜，但进入自动上下文注入（`bootstrap`）必须过信任门控，防止跨 Agent 持久提示注入；硬删除对所有受管存储与未来同步设备生效且不复活。
3. **单二进制极简部署**：纯 Rust 单二进制 `silt` 交付（内置 SQLite ≥ 3.51.3 与 zstd），零外部运行时依赖；不配置云同步即纯本地单机，配置 Cloudflare 后支持客户端 E2EE 多设备同步。

---

## 2. 总体拓扑与通信架构

```text
  Claude Code / Codex / Antigravity / T3 Code
         │ stdio                    │ Lifecycle Hook (SessionStart / compact)
         v                          v
     silt mcp                   silt hook            silt CLI / Tauri 桌面客户端
  (rmcp stdio 协议终止点;         (现场采集 cwd /        (人类管理 / 审批 / 浏览)
   现场采集 cwd/git/env;          git remote / env)
   仅依赖 AgentApi)                     │                          │
         │                              │                          │
         └──────────────┬───────────────┴──────────────────────────┘
                        │ HTTP over UDS (`~/.siltbed/run/memoryd.sock`, 0600)
                        │ 仅暴露 `/v1/*`（AgentApi 与 HumanApi 严格分离）
                        v
               silt daemon (memoryd)  [单写者进程, flock 独占, peer_cred UID 校验]
                 ├── 采集器调度（Watcher 唤醒 + 游标同事务 + 定期 stat 对账）
                 ├── 索引追赶器（消费 change_log 异步更新 index.db）
                 ├── 脱敏与证据核验器（DFA 预算保护 + quote 异步匹配）
                 ├── store.db  （唯一真相库：WAL + synchronous=FULL + secure_delete=ON）
                 └── index.db  （衍生索引库：普通 FTS5 + secure-delete=1；可删可重建）
                        │
                        │ (Phase 2 可选：不配置则完全不启用)
                        v
          Cloudflare Worker + D1/R2（盲中继：仅存随机 ID、序号与 AES-256-GCM 密文）
```

### 为什么 `memoryd` 只暴露 `/v1/*` 而不直接挂 `/mcp`？

1. **消除双接口维护**：CLI、Hook、桌面客户端本来就需要 `/v1/*` RPC，MCP 协议终止在 `silt mcp` 并复用同一套 `/v1/*`，无需两套服务端面。
2. **冷启动体验无卡顿**：即使 `memoryd` 尚未启动或正在重启，`silt mcp` 仍能立即完成 MCP `initialize` 握手并列出工具，首次工具调用时再按需拉起 `memoryd`。
3. **规避 macOS TCC 权限拦截**：`cwd`、`git remote` 与会话环境变量必须在 Agent 现场（`silt mcp` / `silt hook`）采集后随请求上报，`memoryd` 常驻进程绝不主动扫描 `~/Desktop` 或 `~/Documents` 下的用户项目目录。
4. **编译期权限隔离**：`AgentApi`（`siltbed-api`）与 `HumanApi`（`siltbed-human-api`）是两个 crate，共用的连接层在 `siltbed-rpc`；`siltbed-mcp` 只依赖 `siltbed-api`，在编译期无法调用审批、锁定或硬删除接口。

---

## 3. 本地通信与守护进程约束

| 维度 | 冻结规则 |
| :--- | :--- |
| **本地传输** | macOS / Linux 使用 **HTTP over Unix Domain Socket**（`~/.siltbed/run/memoryd.sock`）；UDS 故障**绝不静默降级到 TCP**。Windows（Phase 1B+）采用 `127.0.0.1` 随机端口 + 每次启动轮换 Bearer Token + 用户级 ACL。 |
| **文件权限与鉴权** | `~/.siltbed/` 与 `run/` 为 `0700`，socket / 锁文件 / 数据库为 `0600`；校验目录所有者；每个 UDS 连接通过 Tokio `peer_cred` 校验对端 UID 与当前进程一致；拒绝浏览器 `Origin`，校验 `Host`，客户端禁用代理与 HTTP 重定向。 |
| **Socket 路径上限** | macOS UDS 路径上限约 104 字节，绑定与连接前显式校验长度并给出清晰报错（提示使用更短的 `SILTBED_HOME`）。 |
| **单实例与按需拉起** | 使用 `flock` 文件锁保证单实例，仅持锁者可清理失效 socket、执行迁移与打开写连接。按需拉起时执行 `setsid` 脱离进程组，**重定向 stdin/stdout/stderr** 防止 Hook 挂起等待管道关闭；清空环境变量仅按白名单传递，避免 `memoryd` 继承 Agent 的 API Key；工作目录固定为数据目录。 |
| **版本协议检查** | `/v1/hello` 返回 `rpc_version`、`store_schema_version`、`sqlite_version` 与 `daemon_pid`；仅允许更高版本客户端请求旧版 daemon 优雅退出。 |

---

## 4. Workspace Crate 依赖图（严格单向无环）

```text
apps/silt (唯一二进制 `silt`)
 ├── siltbed-core       [纯领域类型、ID、枚举、信任门控、CJK 预算器；零 I/O]
 ├── siltbed-adapters   [TranscriptAdapter trait、各家日志解析、T3 作者判定；仅依赖 core，无 DB]
 ├── siltbed-embed      [Embedder trait、内置本地模型、模型下载；仅依赖 core，无 DB]
 ├── siltbed-reflect    [后台整理：排版提示、调用本机 Agent 或自定义接口、核对引文；仅依赖 core + embed(密钥、HTTP)，无 DB]
 ├── siltbed-store      [store.db & index.db 迁移与存取；唯一直接依赖 rusqlite]
 ├── siltbed-rpc        [/v1 路径、错误码、UDS 连接；能访问任何路径，MCP 不得依赖]
 ├── siltbed-api        [AgentApi；供 CLI/MCP/Tauri 复用]
 ├── siltbed-human-api  [HumanApi：审批、锁定、硬删除、维护；只供 CLI/Tauri]
 ├── siltbed-daemon     [memoryd 服务、flock、peer_cred、采集与索引编排；不含 MCP]
 └── siltbed-mcp        [rmcp 3.16 stdio 服务；仅依赖 core + api(AgentApi)]

apps/desktop (可选的桌面客户端；独立 Cargo 工作区与锁文件，根工作区排除它)
 ├── ui/                [React + TypeScript + Vite；只负责显示，不能自己宣布「已验证」]
 └── src-tauri/         [Tauri 外壳：窗口、命令登记、macOS 系统验证]
      └── siltbed-app   [客户端的全部逻辑，在根工作区内；依赖 core + rpc + human-api，不依赖 Tauri]
```

- **社区扩展模型**：所有外部 Agent 适配器集中放在 `crates/siltbed-adapters/src/`（一个 crate、每家一个模块），静态注册，首期不做动态插件 ABI。
- **桌面客户端可拔插**：`cargo build --workspace` 不编译 Tauri，也不需要 Node；不装客户端时一切照旧。客户端只走 `/v1/*`，不打开数据库；守护进程没在运行时才用已安装的 `silt` 拉起，绝不替换正在运行的守护进程。细节见 [PHASE_3_PLAN](PHASE_3_PLAN.md)。
- **核对「我看到的状态」**：人类的改动请求可带 `expected_state`（最新版、生效版、锁定、归档提议、取代目标等）。`siltbed-store` 在同一个写事务里、写入之前核对，不符就零写入并返回 `409 memory_changed`。客户端必带，命令行不带时行为不变。
- **后期扩展目录**：`workers/sync-worker/`（Phase 2 Cloudflare Worker）按阶段创建，当前不留空工程。

---

## 5. 双库分离与一致性机制

SQLite WAL 模式下跨 `ATTACH` 数据库提交不具备崩溃原子性，因此两库遵循**单向因果追赶**：

1. **写入路径**：`memoryd` 单写线程在 `store.db` 的同一短事务内提交：业务记录 + 采集文件游标 + `change_log(seq)`。
2. **异步索引**：索引器按 `index_meta.applied_seq` 顺序消费 `change_log`，在独立事务中更新 `index.db`（确定性输入：仅由真相库行与 `render_version` 决定，保证增量构建 == 全量重建）。
3. **写后即可搜**：`remember` 返回提交序号 `commit_seq`；紧随其后的 `recall` 若检测到 `applied_seq < commit_seq`，短时等待索引追赶或合并未索引增量，避免刚写入却搜不到。
4. **真相回查（杜绝删除泄露）**：`index.db` 仅输出候选 ID；所有召回结果返回前必须回查 `store.db` 验证版本状态、项目边界、墓碑与证据有效性。
5. **损坏恢复策略**：
   - `index.db` 损坏或 `store_epoch` / `tokenizer_version` / `render_version` 不匹配 → 直接删库全量重建。
   - `store.db` 损坏 → 立即停止写入、由人类命令把 `.db`/WAL/SHM/日志一起移入 `quarantine/`，再恢复备份，**严禁静默新建空库冒充恢复成功**。
   - `PRAGMA integrity_check(1)` 要读完整个库。真相库在备份前、恢复前、`silt doctor` 中检查，启动时不查，不阻塞按需冷启动；`index.db` 在索引线程打开它时检查，此前只有 `recall` 不可用。

---

## 6. 采集、检索与同步纵览

### 6.1 L1 采集管道
- **数据源**：Phase 1A 优先打通 Claude Code + Codex（内置 Rust `zstd` 解码 `.jsonl.zst` 与 `archived_sessions/`）+ T3 作者判定（详见 `docs/ROADMAP.md` Phase 0 核验），随后接入 Antigravity。
- **字段级流式解析**：流式读取 JSONL，直接跳过大段 tool output 与加密 reasoning 不做字符串分配，设单行字节上限；尾部不完整半行或未闭合工具动作组停在开头等待下次重读（不在游标暂存正文或动作）；未知行类型走白名单策略记入 `ingest_issues`（仅记位置、原因、类型、结构与字节长度，不存任何正文或脱敏片段）供 `silt doctor` 审计覆盖率。
- **秘密脱敏**：入库前执行带 regex 编译上限、lazy DFA 内存预算与单段文本长度上限的秘密扫描器（不分块，避免边界漏检）；扫描异常时拒绝入库并隔离记录。
- **作者与来源判定**：保存厂商原始判定字段白名单（`vendor_meta`）与 `author_rule_version`，支持规则演进后重算。

### 6.2 检索演进管道（评测驱动）
1. **词法基线（Phase 1A）**：`index.db` 使用普通 FTS5 表（开启 `secure-delete=1`），三列索引：`bi`（CJK bigram）、`uni`（CJK 单字，确保“锁”等单字查询命中）、`ident`（代码标识符原串 + `camelCase`/`snake_case`/路径切分，版本号整体保留）。长 Turn 分块索引，返回时按 Turn 聚合；时间默认作过滤与排序特征。
2. **LLM 双语查询扩展（Phase 1B 第一步）**：`recall` 支持 `queries[]` 数组，由调用方模型零成本提供中英文同义/代码改写并融合。
3. **语义与精排（Phase 1B 按评测推进）**：基于真实基准集（Recall@5 / MRR / focus / noise / abstention / false-abstention），仅在可测量提升时依次启用跨语言向量 Hybrid（SQLite BLOB + Rust SIMD，OpenAI-compatible / Ollama，维度不匹配硬报错、超时无缝回退 FTS5）、可选 Rerank API 与带超级节点上限的轻量图扩展。
4. **排序不变量**：曝光（召回/注入）绝不提升信任（1A 不落 `last_seen` 避免读放大写）；信任加权采用离散档位乘法 `relevance × trust`（并在评测中与不乘 trust 做消融对照）。

### 6.3 多设备 E2EE 同步（Phase 2）
- 默认单机；配置自托管 Cloudflare（Worker + D1/R2）后按 `base_version_id` 因果祖先做 OpLog 增量同步（绝不依赖设备时钟 LWW）。
- 云端仅见随机对象 ID、序号与密文大小；`sync init` 默认仅同步 L2，L1 同步显式开启并采用每会话独立 DEK（AES-256-GCM）。
- 并发修改保留显式冲突分支；人类 `pinned` 优先于未观测到锁定的 Agent 修改。
