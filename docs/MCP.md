# MCP 工具面与 Hook 协议规范

本文档定义 `silt mcp` 的 5 工具极简契约、信任门控交互、预算打包与生命周期 Hook 接入规则。

> **渐进注册纪律**：在工具后端逻辑尚未真实实现前，`silt mcp` 的 `tools/list` **不注册假工具**（初始化阶段为空列表，实现一个注册一个）。

---

## 1. 5 个正交 MCP 工具（唯一 Agent 协议面）

| 工具名 | 权限 | 职责 | 关键入参与不变量 |
| :--- | :---: | :--- | :--- |
| `bootstrap` | 读 L2 | 获取当前上下文的精简记忆摘要（供无 Hook 客户端显式调用） | 复用与 Hook 完全一致的 Rust 渲染与预算逻辑（默认 ~800 tokens）；注入块带固定标签 `<siltbed_memory>...</siltbed_memory>`，工具描述明示上下文已有该标签时勿重复调用。HTTP/无 cwd 场景未显式传 `project` 时仅返回 `global`。 |
| `recall` | 读 L1/L2 | 统一检索或无关键词枚举会话/记忆 | 支持 `queries[]`（多语/同义改写数组）、`layer (refined\|transcripts\|all)`、`project (current\|global\|all\|项目 ID\|绝对路径)`、`after` / `before` / `as_of`、`cursor`；返回默认 ~4k tokens 上限、显式 `match_quality (strong\|weak\|none)`、关系前缀行（`supersedes:` / `stance: rejected`）与索引追赶状态；L1 片段统一标为不可信历史引用。 |
| `open` | 读 L1/L2 | 按 ID/ref/cursor 展开 L2 详情、版本史与证据，或前后分页展开 L1 原文窗口 | 支持读取 `handoff` 正文（标明未核实）；取消/超时时不推进游标。 |
| `remember` | 写 L2 | 统一新增、更新或取代精炼记忆 | 必填 `title`、`body`、`scope`、`category`、`reason`；可选 `topic_key`、`stance (affirmed\|rejected)`、`lifecycle (durable\|handoff)`、`valid_from`、`quote`、`refs[]`、`idempotency_key`。更新已有记忆或命中已有 `topic_key` 时 **`expected_version` 必填**（缺失返回 `topic_conflict` / `version_required`）；服务端异步核验 `quote` 并返回 `source_state (pending\|matched\|ambiguous\|unmatched)`；多仓库父目录无法唯一判定项目时硬报错 **`ambiguous_project`** 并附候选列表。 |
| `archive` | 写 L2 | 软归档过时或已完成的记忆 | 必填 `memory_id`、`expected_version`、`reason`；受 `pinned` 与信任门控约束——对人类已确认条目，Agent 的归档只生成 `propose_archive` 提议；对 `pinned` 条目直接拒绝。 |

**永久删除（`purge`）、人工审批（`review` / `approve`）、锁定（`pin`）绝不暴露给 MCP**，仅存在于人类 CLI（`HumanApi`）与未来 Tauri 客户端。

**访问档位**（`silt access`，规则见 [MODULES_AND_ACCESS.md](MODULES_AND_ACCESS.md) §3）：

| 档位 | 能用的工具 | Hook 注入 |
| :--- | :--- | :---: |
| `full`（默认） | 全部 5 个 | 有 |
| `write_only` | 只有 `remember`，回答固定为「已提交」，不透露库里有什么 | 无 |
| `human_only` | 无 | 无 |

守护进程对每个 `/v1/agent/*` 请求检查档位，不允许时返回 `agent_access_disabled`。`tools/list` 按档位过滤只是为了省去无用的工具说明，拦截不靠它。

---

## 2. 上下文预算与 CJK 分级递减打包

- **Token 估算（待 Phase 0/1A 校准的纯函数基线）**：中文/CJK 字符按 `1.5 token/字`，其余 ASCII/拉丁字符按 `4 字符/token` 估算。
- **`bootstrap` 分级递减打包（默认预算 800 tokens）**：
  1. 优先级：`pinned` / `human_approved` 长期规则与否决（`stance=rejected`） > 已验证项目决策 > 活跃 `handoff` 元信息（仅注入来源/时间/分支/ID，正文按需 `open`）。
  2. 前几条高优记忆给足正文，后续条目按递减预算压成精简摘要；超出正文预算的剩余有效记忆降级为单行 `title + id` 目录，供模型按需 `open`。
  3. 渲染过程**纯确定性、零 LLM 调用**。

---

## 3. 生命周期 Hook 集成

- **SessionStart 与压缩重注入**：
  - 复用 `SessionStart` Hook（同时覆盖 Claude Code 与 Codex 的 `compact` 来源，在上下文压缩后自动重注入 `<siltbed_memory>` 摘要，不再维护两套重复处理器）。
  - Hook 执行必须有严格超时并在 `memoryd` 故障时**静默放行**，绝不阻塞 Agent 启动。
- **现场元数据采集（避开 macOS TCC）**：
  - `silt hook` 与 `silt mcp` 在 Agent 当前进程现场解析 `cwd`、`git remote`（剥离凭据）与会话环境变量，随 `/v1/*` 请求上报给 `memoryd`。
- **稳定的 Hook 命令路径**：
  - Codex 等客户端按 Hook 定义哈希缓存信任，因此 `silt setup` 写入的 Hook 命令必须使用稳定路径且不含版本号；修改任何外部客户端配置前必须先备份至 `~/.siltbed/backups/file_safety/` 并记录脱敏账本，支持 `silt setup --dry-run` 与卸载还原。
