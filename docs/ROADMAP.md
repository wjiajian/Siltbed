# Siltbed 路线图与 Phase 0 实测清单

---

## Phase 0：本机实测验证（1~2 天，进入 Phase 1A 编码前的强制门禁）

以下假设**必须用真实环境测出结论后才能写进适配器与配置代码**，严禁拍脑袋硬编码：

| 编号 | 实测项 | 验证目标 | 状态 | 实测结论 |
| :---: | :--- | :--- | :---: | :--- |
| P0-1 | Hook 环境变量与压缩触发 | 核实 Claude Code 与 Codex 在 `SessionStart`（含 `compact`）Hook 中能否拿到 `T3CODE_THREAD_ID`、`CLAUDE_CODE_SESSION_ID` 等上下文变量，以及合理超时阈值 | 待测 | _待填入_ |
| P0-2 | macOS TCC 与沙箱连通性 | 验证按需拉起与 `launchd` 启动的 `memoryd` 权限差异；验证 Claude / Codex 沙箱内运行的 `silt mcp` / `silt hook` 能否正常连接 `~/.siltbed/run/memoryd.sock` | 待测 | _待填入_ |
| P0-3 | 三家日志格式与稳定 ID | 核对 Claude、Codex（含 `.zst` 解码与 `archived_sessions/`）、Antigravity（确认全部 `brain` 根目录及 `transcript.jsonl` vs `transcript_full.jsonl` 关系）的稳定消息 ID、分叉结构与字段白名单 | 待测 | _待填入_ |
| P0-4 | T3 作者判定规则 | 核对 T3 `statev2.sqlite` 中 `createdBy=user` + `web/mobile` 与 `user/server` 的准确语义、Schema 校验指纹与只读短查询延迟 | 待测 | _待填入_ |
| P0-5 | Claude 原生记忆截胡率 | 用自然说法（“记住这个…”）测试约 20 次，统计 Claude 写入自身原生记忆 vs 调用 `silt` MCP 的比例，校准 `AGENTS.md` / Hook 引导文案 | 待测 | _待填入_ |
| P0-6 | 合成样本与初始评测基线 | 在仓库 `fixtures/` 构建三家**手工合成**样本；在本机 `~/.siltbed/evals/` 冻结首批 30 条真实回归查询（含正例、同话题无答案负例与跨项目负例） | 待测 | _待填入_ |

---

## Phase 1A：最小跨 Agent 本地安全闭环（MVP）

**交付范围**：
- `siltbed-core`：领域模型、信任门控、`topic_key`/`stance=rejected`、CJK 分级递减预算器、脱敏器（DFA 预算保护）。
- `siltbed-store`：`store.db` + `index.db`（FTS5 `bi`/`uni`/`ident` + `secure-delete=1`）、`change_log` 追赶、双层 HMAC 墓碑、快照读与 `store.db` 回查、`quick_check` 与损坏库隔离。
- `siltbed-adapters`：先通 Claude Code + Codex（内置 `zstd` 流式解析）+ T3 只读作者判定，再接 Antigravity；配解析覆盖率审计与脱敏异常隔离区。
- `siltbed-daemon` & `siltbed-api`：单写者 `memoryd`（UDS `/v1/*`、`flock`、`peer_cred`、按需 `setsid` 拉起、每日备份与 `purge` 备份轮换）。
- `siltbed-mcp` & `silt` CLI：5 工具完整实现（`bootstrap` / `recall` / `open` / `remember` / `archive`）；`SessionStart`（含 `compact`）Hook；`silt doctor`、`silt review`（支持按会话批量驳回）、`silt pin`、`silt purge`、`silt preview --as <agent>`、`silt ingest --dry-run`、`silt setup`（含备份账本、`--dry-run` 与卸载还原）。
- 本机 `~/.siltbed/evals/` 扩充至 ≥ 100 条（含独立盲测集）。

**强制验收门禁**：
1. 采集中途崩溃、日志轮转、`.zst` 压缩与重复导入，恢复后无遗漏、无错误合并。
2. 硬删除后立即查询、重启、重建 `index.db`、重扫厂商源日志，均不可复活，且 FTS/证据原文无残留。
3. 恶意提示诱导写入、伪造 `quote`、过短引用与粘贴内容均无法进入其他 Agent 的 `bootstrap`。
4. Claude 写入项目记忆后，Codex / Antigravity 立即可按 ID 读取并在跨会话中召回；`memoryd` 故障时 Hook 超时放行不阻塞启动。
5. 增量建索引结果与删除 `index.db` 全量重建结果完全一致。

---

## Phase 1B：质量量化、常驻与语义升级

- `launchd` 常驻服务管理（基于 Phase 0 TCC 结论）与 `silt undo-session <id>`（生成补偿版本，保留后续人工修改）。
- `recall(queries[])` LLM 双语查询扩展与评测对比。
- 评测驱动的跨语言向量 Hybrid（SQLite BLOB + Rust SIMD，OpenAI-compatible / Ollama，可选 `local-onnx`；模型/维度不匹配硬拒绝、超时无感回退 FTS5）。
- 可选 Rerank API、`needs_review` 软复审提示、`ingest --since`、Claude 原生记忆只读导入（标为 `agent + proposed`）。
- 仅当评测集证明存在多跳关联缺口时，启用带超级节点上限的轻量图扩展。

---

## Phase 2：Cloudflare 多设备 E2EE 同步

- `workers/sync-worker`（Cloudflare Worker + D1/R2，一键自托管）。
- 客户端 AES-256-GCM 端到端加密：默认仅同步 L2；L1 同步显式开启并采用每会话独立 DEK。
- 基于 `base_version_id` 的因果 OpLog 合并（显式保留 `conflict` 分支，`pinned` 优先）、双层删除墓碑同步与 `project.no_egress` 409 拦截。
- 双设备离线并发修改、重复投递、删除防复活端到端集成测试。

---

## Phase 3：Rust + Tauri 桌面客户端与后台 `Reflect`

- `apps/desktop`（Rust + Tauri，统一走 `siltbed-api` UDS RPC，绝不独立持 SQLite 写锁）：跨 Agent 统一时间线、父子子 Agent 树、L2 批量审批/冲突合并/一键溯源原文。
- 后台异步沉淀与 `Reflect` Worker（产物默认 `proposed`，严禁静默覆盖人工编辑与 `pinned` 条目）。

---

## 明确不做（Won't Do）

- 不在 Phase 1 引入递归目录/图遍历、脑科学扩散激活或默认神经精排。
- 不扩张至超过 5 个 MCP 工具，不引入双语言运行时（Node/Python）。
- 不反向写入各厂商私有会话数据库（如伪造 Antigravity protobuf 或 Codex JSONL）。
- 不默认长期保存未脱敏全量原始工具输出与 reasoning。
