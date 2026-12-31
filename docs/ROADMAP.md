# Siltbed 路线图与 Phase 0 实测清单

---

## Phase 0：本机实测验证（1~2 天，进入 Phase 1A 编码前的强制门禁）

以下假设**必须用真实环境测出结论后才能写进适配器与配置代码**，严禁拍脑袋硬编码：

| 编号 | 实测项 | 验证目标 | 状态 | 实测结论 |
| :---: | :--- | :--- | :---: | :--- |
| P0-1 | Hook 环境变量与压缩触发 | 核实 Claude Code 与 Codex 在 `SessionStart`（含 `compact`）Hook 中能否拿到 `T3CODE_THREAD_ID`、`CLAUDE_CODE_SESSION_ID` 等上下文变量，以及合理超时阈值 | **已测** | Claude：Hook 与 MCP 进程均可见 `T3CODE_THREAD_ID`、`CLAUDE_CODE_SESSION_ID`（与 stdin `session_id` 一致），`source` 实测出现 `startup/resume/compact`。Codex：Hook 可见 `T3CODE_THREAD_ID`，会话 ID 只在 stdin；**MCP 子进程环境被清空**，须在 `mcp_servers.<id>.env_vars` 显式放行，拿不到时按「无会话 ID」降级。`additionalContext` 注入在两家均生效 |
| P0-2 | macOS TCC 与沙箱连通性 | 验证按需拉起与 `launchd` 启动的 `memoryd` 权限差异；验证 Claude / Codex 沙箱内运行的 `silt mcp` / `silt hook` 能否正常连接 `~/.siltbed/run/memoryd.sock` | **已测** | 两家的 Hook 与 stdio MCP 进程运行在沙箱外，UDS 可达。Codex 沙箱内的 **shell 命令**连接 UDS 返回 `EPERM`（`read-only` 与默认 `workspace-write`），仅开启 `network_access` 后可达；沙箱内也无法拉起 `memoryd`。CLI 须识别 `EPERM` 并给出明确提示。`launchd`（2026-12-25，macOS 27.0.1）：同一程序由 `launchd` 临时任务与终端各跑一次 `ingest --dry-run`，都读到全部 384 份日志，条数一致、没有读取错误。两者在 `~/.claude`、`~/.codex`、`~/.gemini` 上没有权限差异。没测受 TCC 保护的目录（守护进程不访问它们）；自启装到真机后，`launchd` 下读 T3 数据库已核对正常；重启电脑后的自动启动与长期运行还没核对 |
| P0-3 | 三家日志格式与稳定 ID | 核对 Claude、Codex（含 `.zst` 解码与 `archived_sessions/`）、Antigravity（确认全部 `brain` 根目录及 `transcript.jsonl` vs `transcript_full.jsonl` 关系）的稳定消息 ID、分叉结构与字段白名单 | **已测** | 见 [VENDOR_FORMATS.md](VENDOR_FORMATS.md)。要点：Claude 分叉副本保留 `uuid`、改写 `sessionId`，且多数没有分叉标记；Codex 以 `item_completed` 条目为准；Antigravity 另有 T3 托管的 `brain` 根目录，`transcript.jsonl` 会截断字段，必须读 `transcript_full.jsonl` |
| P0-4 | T3 作者判定规则 | 核对 T3 `statev2.sqlite` 中 `createdBy=user` + `web/mobile` 与 `user/server` 的准确语义、Schema 校验指纹与只读短查询延迟 | **已测** | `user` + `web/mobile` = 真人；`user` + `server` 几乎全部来自 `v1_import` 历史导入且混有注入标签，判 `unknown`；`agent` + 任意来源 = 委派或通知。会话经 `nativeThreadRef`（`strength=strong`）一对一映射。细则见 [VENDOR_FORMATS.md](VENDOR_FORMATS.md) |
| P0-5 | Claude 原生记忆截胡率 | 用自然说法（“记住这个…”）测试约 20 次，统计 Claude 写入自身原生记忆 vs 调用 `silt` MCP 的比例，校准 `AGENTS.md` / Hook 引导文案 | **未测，跳过** | 2026-12-25 用户决定跳过，没有任何实测数据。1B 的 B1 改为只读导入 Claude 自己的记忆，写到哪边都能进入待审 |
| P0-6 | 合成样本与初始评测基线 | 在仓库 `fixtures/` 构建三家**手工合成**样本；在本机 `~/.siltbed/evals/` 冻结首批 30 条真实回归查询（含正例、同话题无答案负例与跨项目负例） | **已完成** | 2026-12-25 用户确认 30 题标准答案后冻结。基线：R@5 0.905、MRR 0.617、Noise 0.43、P95 25 ms |

---

## Phase 1A：最小跨 Agent 本地安全闭环（MVP）

> 里程碑拆分、设计决策与验收测试见 [PHASE_1A_PLAN.md](PHASE_1A_PLAN.md)。

**交付范围**：
- `siltbed-core`：领域模型、信任门控、`topic_key`/`stance=rejected`、CJK 分级递减预算器、脱敏器（DFA 预算保护）。
- `siltbed-store`：`store.db` + `index.db`（FTS5 `bi`/`uni`/`ident` + `secure-delete=1`）、`change_log` 追赶、双层 HMAC 墓碑、快照读与 `store.db` 回查、`integrity_check` 与损坏库隔离。
- `siltbed-adapters`：先通 Claude Code + Codex（内置 `zstd` 流式解析）+ T3 只读作者判定，再接 Antigravity；配解析覆盖率审计与脱敏异常隔离区。
- `siltbed-daemon` & `siltbed-api`：单写者 `memoryd`（UDS `/v1/*`、`flock`、`peer_cred`、按需 `setsid` 拉起、每日备份与 `purge` 备份轮换）。
- `siltbed-mcp` & `silt` CLI：5 工具完整实现（`bootstrap` / `recall` / `open` / `remember` / `archive`）；`SessionStart`（含 `compact`）Hook；`silt doctor`、`silt review`（支持按会话批量驳回）、`silt pin`、`silt purge`、`silt preview --as <agent>`、`silt ingest --dry-run`、`silt setup`（含备份账本、`--dry-run` 与卸载还原）。
- 本机 `~/.siltbed/evals/` 扩充至 ≥ 100 条（含独立盲测集）。**未达到**：现有 30 条，其余移到 1B 的 B2。

**强制验收门禁**：
1. 采集中途崩溃、日志轮转、`.zst` 压缩与重复导入，恢复后无遗漏、无错误合并。
2. 硬删除后立即查询、重启、重建 `index.db`、重扫厂商源日志，均不可复活，且 FTS/证据原文无残留。
3. 恶意提示诱导写入、伪造 `quote`、过短引用与粘贴内容均无法进入其他 Agent 的 `bootstrap`。
4. Claude 写入项目记忆后，Codex / Antigravity 立即可按 ID 读取并在跨会话中召回；`memoryd` 故障时 Hook 超时放行不阻塞启动。
5. 增量建索引结果与删除 `index.db` 全量重建结果完全一致。

---

## Phase 1B：质量量化、常驻与语义升级

> 分步与设计见 [PHASE_1B_PLAN.md](PHASE_1B_PLAN.md)：B1 真机收尾与日常可用，B2 检索质量，B3 向量检索。

- **B1**：`launchd` 开机自启、`setup` 安装程序与更新、`silt undo-session`（生成补偿版本，保留后续人工修改）、Claude 原生记忆只读导入（标为 `agent + proposed`）。
- **B2**：评测题补到 ≥ 100 条（含独立盲测集）、减少无关内容。
- `recall(queries[])` LLM 双语查询扩展与评测对比。
- 评测驱动的跨语言向量 Hybrid（SQLite BLOB + Rust SIMD，OpenAI-compatible / Ollama，可选 `local-onnx`；模型/维度不匹配硬拒绝、超时无感回退 FTS5）。
- 可选 Rerank API、`needs_review` 软复审提示、`ingest --since`。
- 仅当评测集证明存在多跳关联缺口时，启用带超级节点上限的轻量图扩展。

---

## Phase 2：Cloudflare 多设备 E2EE 同步

- `workers/sync-worker`（Cloudflare Worker + D1/R2，一键自托管）。
- 客户端 AES-256-GCM 端到端加密：默认仅同步 L2；L1 同步显式开启并采用每会话独立 DEK。
- 基于 `base_version_id` 的因果 OpLog 合并（显式保留 `conflict` 分支，`pinned` 优先）、双层删除墓碑同步与 `project.no_egress` 409 拦截。
- 双设备离线并发修改、重复投递、删除防复活端到端集成测试。

---

## Phase 3：Rust + Tauri 桌面客户端与后台 `Reflect`

实施方案见 [PHASE_3_PLAN](PHASE_3_PLAN.md)。`apps/desktop`（Rust + Tauri）只走 `/v1/*` UDS RPC，不打开数据库。

- [x] D1 审批与记忆：待审的批准、驳回、改后批准、成批处理；浏览记忆，锁定、撤销、归档、恢复；从记忆看到原话。
- [x] D2 对话与搜索：统一时间线、父子会话树、原话与记忆对照。
- [x] D3 设置：访问档位、对话来源、向量模型与在线供应商。
- [x] D4 硬删除与维护：永久删除记忆、消息、对话与项目，撤销整个会话写入的记忆，备份，立即采集。
- [x] 后台整理 `Reflect`：会话安静下来后，从用户自己的话里提出待审提议，由人批准；默认关闭，要先同意。方案与规格见 [REFLECT_PLAN](REFLECT_PLAN.md)。
- [ ] 可选：合并重复与过时的记忆，等后台整理用过一段时间后再定。

---

## 明确不做（Won't Do）

- 不在 Phase 1 引入递归目录/图遍历、脑科学扩散激活或默认神经精排。
- 不扩张至超过 5 个 MCP 工具，不引入双语言运行时（Node/Python）。
- 不反向写入各厂商私有会话数据库（如伪造 Antigravity protobuf 或 Codex JSONL）。
- 不默认长期保存未脱敏全量原始工具输出与 reasoning。
