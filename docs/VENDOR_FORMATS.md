# 厂商日志格式与作者判定规范（Phase 0 实测）

> 实测日期 2026-12-22。版本：Claude Code 2.1.299–2.1.352、Codex 0.164–0.179、T3 Code 迁移号 164。
> 本文只记录结构、枚举与判定规则，不含任何真实对话。**实现适配器时以本文为准，不得读取开发者本机的真实日志**；样本一律手工合成。
> 未列出的行类型、内容块类型和字段都视为未知：跳过，不得猜测含义。未知的行类型与内容块类型记 `ingest_issues`；未知字段不记。

## 0. 通用规则

- 逐行流式读取。只有以 `\n` 结尾的行才算完整；尾部半行不消费、不推进游标、不报错。
- 单行上限 16 MiB（实测最大约 7.6 MB）。超限时流式跳到行尾，记 `line_too_long`，继续处理后续行。
- 工具输出、reasoning、`base_instructions` 等字段用 `serde::de::IgnoredAny` 跳过，不分配字符串。
- 逐行读取、分批、动作成组、续读由共用底层负责，规则见 `PHASE_1A_PLAN.md` §3.12。
- 时间统一转 UTC 毫秒。
- **失败安全**：任何判定拿不准时 `author_kind = unknown`。误判为 `human` 是安全缺陷，误判为 `unknown` 只是少一次自动升格。
- 注入块 `<siltbed_memory>…</siltbed_memory>` 在任何角色的文本中都要剥除后再入库（防回声）；未闭合的标签剥到文本末尾。
- **引用标签的配对**（各厂商列出的、整体计入 `quoted_spans` 的标签块）：标签可带属性。开标签带 `id` 时（实测 `pasted_content` 的开闭标签带同一个随机 `id`），只有同名且 `id` 完全相同的闭标签才关得上它，两者之间的同名标签都是内容；`id` 读不懂就当作永远关不上。不带 `id` 时按同名标签的嵌套计数，只有不带 `id` 的闭标签才算数，带 `id` 的（或 `id` 读不懂的）闭标签当作内容；里面遇到带 `id` 的同名开标签时，先按上面的规则等它自己的闭标签，其间一概不计数，关上之后再继续数，它的 `id` 读不懂则一直计到文本末尾。未闭合的计到文本末尾。多余的闭标签（没有开着的同名块）说明前面某处配错了，无从知道哪一段是用户写的：从第一个同名开标签起、到最后一个多余的闭标签为止全部计入；它前面没有同名开标签时，从文本开头算起。

## 1. Claude Code（`provider = "claude_code"`）

**位置**：`<claude_home>/projects/<编码后的 cwd>/<session-uuid>.jsonl`；子 Agent 在 `<session-uuid>/subagents/agent-<id>.jsonl`。文件名与 `subagents/` 的上级目录名都必须是 UUID：不是 UUID 的目录不进入，不是 UUID 的 `.jsonl` 只计数。
同目录的 `tool-results/`、`memory/`（格式见 §1.1，另行导入）、`subagents/model-calls/`、`*.json`、`*.record` 不采集。

**行结构**：`type` ∈ `user | assistant | system | attachment` 的行带有 `uuid`、`parentUuid`、`sessionId`、`timestamp`（ISO 8601）、`cwd`、`gitBranch`、`version`、`entrypoint`、`isSidechain`。

| 行 | 处理 |
| :--- | :--- |
| `user` 且 `message.content` 含 `tool_result` 块 | 不产出事件；只用 `tool_use_id` 与 `is_error` 回填动作的 `ok` |
| `user` 其他 | 产出 `role=user` 事件；`content` 可能是字符串，也可能是块数组（取 `text` 块以 `\n` 连接，图片忽略） |
| `assistant` | 一次回复拆成多行，每行一个块、各有独立 `uuid`，共享 `message.id`。`text` → 事件；`tool_use` → 动作摘要；`thinking` → 跳过 |
| `system` + `subtype=compact_boundary` | 不产出事件，但结束当前动作组 |
| `attachment`、其他 `system` | 跳过，已知类型，不记 issue |
| 已知旁路类型 | 静默跳过：`api-request`、`api-request-blob`、`api-request-route`、`api-request-shape`、`last-prompt`、`custom-title`、`ai-title`、`agent-name`、`atis-latch`、`data-flow-records`、`data-flow-incomplete`、`session-owner`、`queue-operation`、`mode`、`permission-mode`、`relocated`、`tools-used`、`pr-link`、`cost-state`、`call-started`、`file-history-snapshot`、`file-history-delta`、`frame-link`、`artifact-comment-monitor`、`artifact-autoreact-ledger` |
| `derived-from` | `sessions[] = {id, type, via}`；仅 `via = "fork"` 时建立 `parent_session_id` |

**幂等键**：`uuid`（全局唯一，单文件内无重复）。
**会话 ID**：以文件名为准，不用行内 `sessionId`（个别分叉副本保留了旧值）。
**分叉**：分叉文件从头复制祖先行，`uuid`、`timestamp` 不变，`sessionId` 通常被改写。多数分叉**没有**任何标记，因此：同一 `uuid` 出现在多个会话时只存一条事件、多条 `session_events` 关联；仅当有 `via=fork` 标记时把子会话中的共享事件标 `inherited=1`，否则保持 `0`，不猜测。

**顺序号**：行首的字节偏移（分叉文件照抄祖先行，偏移只用于会话内排序）。
**会话信息**：`cwd`、`entrypoint`、`version` 取文件开头第一条带该字段的行。子 Agent 会话 ID 为 `<session-uuid>:agent-<id>`，父会话为 `<session-uuid>`。标题不采集，由 T3 提供。
**`inherited`**：由 store 入库时按父会话是否也有该事件判定（`PHASE_1A_PLAN.md` §3.13），适配器不提供。

**动作**（`tool_use`，键为该行 `uuid`；一行有多个块时，从第二个块起在键后加 `:<块序号>`，文本块同此）：

| 工具 | `kind` | `target` |
| :--- | :--- | :--- |
| `Bash` | `command` | `input.command` |
| `Edit`、`Write`、`MultiEdit`、`NotebookEdit` | `file_change` | `input.file_path` 或 `input.notebook_path` |
| `Read` | `file_read` | `input.file_path` |
| `Grep`、`Glob` | `search` | `input.pattern` |
| `WebFetch`、`WebSearch` | `web` | `input.url` 或 `input.query` |
| `Task`、`Agent` | `delegate` | `input.description` |
| `mcp__<server>__<tool>` | `mcp`，`tool=<server>.<tool>` | 空 |
| 其他 | `tool` | 空 |

**作者判定**（自上而下，首个命中生效）：

| 条件 | `author_kind` | `origin_kind` | `author_basis` |
| :--- | :--- | :--- | :--- |
| `role=assistant` | `agent` | `direct` | `role_assistant` |
| `isCompactSummary=true` | `compaction` | `unknown` | `compact_summary` |
| `isSidechain=true` 或来自 `subagents/` | `agent` | `delegated` | `sidechain` |
| `isMeta=true` | `harness` | `unknown` | `is_meta` |
| `origin.kind=task-notification` 或 `promptSource=system` | `harness` | `unknown` | `task_notification` |
| `turnOrigin ∈ {auto_continuation, task_notification}` | `harness` | `unknown` | `turn_origin` |
| `origin.kind=human` | `human` | `direct` | `origin_human` |
| `entrypoint=t3-code` 或 `promptSource=sdk` 且无 `origin` | 交给 §4 的 T3 判定；未命中则 `unknown` | 同左 | `t3_*` / `sdk_unattributed` |
| 其余（含纯终端 `cli`，交互输入标记尚未实测） | `unknown` | `unknown` | `unattributed` |

**字段互相矛盾或不合规时**，一律 `unknown / unattributed`，不看表中后面的行：上述任一标记的类型不对，或字符串超过 200 字符；`origin.kind`、`promptSource`、`turnOrigin` 的值在忽略大小写与分隔符（`-`、`_`、空格）后等于表中某个表示非真人的值，却又不是那个值本身（如 `System`、`autoContinuation`）；`isCompactSummary`、`isSidechain`、`isMeta` 为显式 `null`；`user` 行的 `message.role` 存在而不是 `user`。`assistant` 行的 `message.role` 不是 `assistant` 时按坏行处理（`unexpected_shape`）。`origin` 为 `null` 等同没有。

适用范围：只能识别**已知字段的已知取值**出了问题。字段名变了（例如被改坏成 `isMeda`），或出现表中没有的枚举值（如 `promptSource=webhook`），与格式新增内容无法区分：未知的枚举值不满足表中任何一行的条件，由其余字段决定。厂商若改名或新增非真人来源，要靠实测更新本文。

**真人消息里的非真人片段**：下列标签块整体（含标签）计入 `quoted_spans`：`pasted_content`、`system-reminder`、`artifact-view-context`、`artifact-content-authored-by-others`、`ci-monitor-event`、`command-message`、`command-name`、`command-args`、`create-pr-command`、`local-command-stdout`、`local-command-caveat`、`task-notification`。配对规则见 §0。

**`vendor_meta` 白名单**：用户事件带判定作者用到的字段：`entrypoint`、`promptSource`、`origin.kind`、`turnOrigin`、`isMeta`、`isSidechain`、`isCompactSummary`（缺失的不写）；会话带 `entrypoint`、`version`。助手事件不带。

### 1.1 Claude 自己的记忆文件

> 2026-12-25 在 36 个文件上实测，只统计了键名、类型与长度。

**位置**：`<claude_home>/projects/<编码后的项目路径>/memory/<name>.md`，外加一个索引 `MEMORY.md`（不采集）。编码规则：路径中每个非 `[A-Za-z0-9]` 字符换成 `-`。目录里可能没有任何会话日志。

```markdown
---
name: example-name
description: 一句话说明
metadata:
  node_type: memory
  type: feedback
  originSessionId: 00000000-0000-4000-8000-000000000000
  modified: 2026-01-02T03:04:05.678Z
---

正文（Markdown，可含 [[其他记忆的 name]]）
```

- `name`、`description`、`metadata.type` 全部都有；`node_type`、`originSessionId`、`modified` 约七成有。键在冒号后可能有多个空格。`description` 约三分之一带双引号（按 JSON 字符串解）；单引号按 YAML 规则，`''` 表示一个引号；其余是裸文字，可含冒号。
- `type` 实测为 `project`、`feedback`、`reference`、`user`。
- 大小多在 0.5–5 KB，最大约 55 KB。`description` 最长 168 字符。
- `modified` 在正文不变时也会变，不能用来判断内容有没有变。
- 头部缺失或没有闭合的 `---`、`name` 与 `description` 都没有（或都为空），都按格式不对跳过；只缺一个时用另一个作标题，但 `description` 超长时必须有 `name`。未知的键忽略。

## 2. Codex（`provider = "codex"`）

**位置**：`<codex_home>/sessions/YYYY/MM/DD/rollout-<时间>-<uuid>.jsonl[.zst]` 与 `<codex_home>/archived_sessions/…`。会话会从 `sessions/` 移到 `archived_sessions/`，并从 `.jsonl` 变成 `.jsonl.zst`；内容不变，靠幂等键去重。

**信封**：`{timestamp, type, ordinal, payload}`，部分行另有 `metadata`。`ordinal` 在文件内唯一且单调，直接用作会话内顺序。

**首行** `session_meta.payload`：`id`（须等于文件名中的 uuid，否则首行不可信：作者判 `unknown / unattributed`，会话信息也不采用）、`cwd`、`originator`、`thread_source`、`source`、`cli_version`、可选 `git {branch, commit_hash, repository_url}`、可选 `parent_thread_id`。`base_instructions` 必须跳过。

**只采集** `type=event_msg` 且 `payload.type=item_completed` 的 `payload.item`：

| `item.type` | 处理 |
| :--- | :--- |
| `UserMessage` | `content[]` 中 `type=text` 的 `text`，以 `\n` 连接 → `role=user`；`local_image`（只有 `path`）静默跳过。该条目已不含 AGENTS.md、`environment_context` 等注入 |
| `AgentMessage` | `content[]` 中 `type=Text` 的 `text` → `role=assistant`；`phase`（`commentary` / `final_answer`）进 `vendor_meta` |
| `CommandExecution` | 动作：`kind=command`，`tool=shell`，`target=command`（数组以空格连接后截断），`ok = exit_code==0`；跳过 `aggregated_output` |
| `FileChange` | 动作：`kind=file_change`，`target` = `changes` 的键（路径），每个路径一条；跳过 diff 与内容；`ok = status=="completed"` |
| `McpToolCall` | 动作：`kind=mcp`，`tool=<server>.<tool>`；跳过参数与结果 |
| `Reasoning`、`ImageView`、`Extension`、`ContextCompaction` | 静默跳过，不结束动作组 |

`response_item`、`token_usage_record`、`world_state`、`turn_context`、`compacted`，以及 `event_msg` 的 `token_count`、`thread_settings_applied`、`task_started`、`task_complete`、`turn_aborted` 静默跳过（`task_complete`、`turn_aborted` 用于结束一轮动作聚合）。

**幂等键**：`<thread-uuid>:<item.id>`；一个条目产出多个动作（`FileChange` 有多个路径）时，从第二个起在键后加 `:<n>`（n 从 1 起）。`UserMessage` 的 `id` 是 uuid，`AgentMessage` 是 `msg_…`。

**作者判定**：

| 条件 | `author_kind` | `origin_kind` | `author_basis` |
| :--- | :--- | :--- | :--- |
| `AgentMessage` | `agent` | `direct` | `role_assistant` |
| `thread_source=subagent` | `agent` | `delegated` | `thread_source_subagent` |
| `thread_source` 为其他非 `user` 值（如 `guardian_review`） | `harness` | `unknown` | `thread_source_internal` |
| `originator="T3 Code"` 且 `thread_source=user` | 交给 §4；未命中则 `unknown` | 同左 | `t3_*` / `t3_unattributed` |
| `originator ∈ {"Codex Desktop", "codex-tui"}` 且 `thread_source=user` | `human` | `direct` | `codex_interactive` |
| 其余（含 `codex_exec`） | `unknown` | `unknown` | `unattributed` |

`client_id` 最长 512 字符（T3 Code 里回答提问生成的 ID 实测 241 字符）。同一条消息出现两个不同的 `client_id`，或 `client_id` 过长、类型不对时，消息照常入库但不写 `client_id`；若会话由 T3 Code 托管（表中第四行），作者依据改为 `client_id_conflict`（仍为 `unknown`）。这是日志自己的矛盾，看多少次 T3 也解决不了，所以算作日志的定论；同一条消息的其他副本也不能再判为真人（`PHASE_1A_PLAN.md` §3.8、§3.12）。

**`vendor_meta` 白名单**：用户事件带 `originator`、`thread_source`、`client_id`；助手事件带 `phase`；会话带 `originator`、`thread_source`、`cli_version`。
**会话信息**：`cwd`、`git.repository_url`（作为 `git_remote`）、`parent_thread_id` 取自首行。会话 ID 用文件名中的 uuid。

**`.zst`**：流式解码；游标的 `byte_offset` 指**解压后**偏移。解码中途报错视为尾部不完整：保留已得到的完整行，记 `zstd_truncated`，下次重试。解压总量上限 2 GiB。

## 3. Antigravity（`provider = "antigravity"`）

**位置**（三类根目录都要覆盖）：

1. `<gemini_home>/antigravity/brain/<id>/.system_generated/logs/`
2. `<gemini_home>/antigravity-cli/brain/<id>/.system_generated/logs/`
3. `<t3_home>/userdata/providers/antigravity/*/antigravity-acp/brain/<id>/.system_generated/logs/`

只读 `transcript_full.jsonl`。`transcript.jsonl` 与它行数、`step_index` 完全一致，但会截断长字段（带 `truncated_fields`），仅在前者缺失时回退，并在它的**每个**事件的 `vendor_meta` 标 `truncated=true`（正文可能不完整，不参与 §4 的文字匹配）。

**行结构**：`step_index`（唯一且单调，用作会话内顺序）、`source`、`type`、`status`、`created_at`、`content?`、`tool_calls?[{name, args}]`、`thinking?`、`error?`。

| `type` | 处理 |
| :--- | :--- |
| `USER_INPUT` | 正文（去掉行首空白后）以 `<USER_REQUEST>` 开头时，取它与**最后一个** `</USER_REQUEST>` 之间的文本，其余丢弃；否则取全文。片段规则见下 |
| `PLANNER_RESPONSE` | `content` 非空 → `role=assistant`；`tool_calls` → 动作（`kind=tool`，`tool=name`，`target` 取 `args` 中首个路径或命令类字符串并截断）；跳过 `thinking` |
| `GENERIC` | 工具结果，跳过；`status=ERROR` 时把最近一个动作标 `ok=false` |
| `SYSTEM_MESSAGE`、`CHECKPOINT`、`ERROR_MESSAGE` | 静默跳过 |

`status=RUNNING` 的行会被后续内容补全：遇到处于文件尾部的 `RUNNING` 行时停在该行之前，不推进游标；如果它后面已有更新的行，则视为终态处理。

**用户正文里的非真人片段**：实测 457 条 `USER_INPUT` 全部以 `<USER_REQUEST>` 开头，且恰好一开一闭；`ADDITIONAL_METADATA`、`USER_SETTINGS_CHANGE`、`SKILL` 出现在闭合标签之后，`service` 在里面出现过一次。取出的正文中，`ADDITIONAL_METADATA`、`USER_SETTINGS_CHANGE`、`SKILL`、`service` 标签块计入 `quoted_spans`（保留原文，不算真人原话）；若仍含有 `<USER_REQUEST>` 或 `</USER_REQUEST>`，分不清哪些是用户输入，全文计入。

**幂等键**：`<brain-id>:<step_index>`；同一行的第 n 个工具调用（从 0 起）为 `<brain-id>:<step_index>:<n>`。
**版本**：`transcript.jsonl` 会截断长字段，用较低的 `parser_version`（完整版为 2V，截断版为 2V−1），以后读到完整版时自动覆盖。两个文件是两个来源，各用自己的路径作 `locator`。
**作者判定**：`USER_EXPLICIT` **不等于真人**（T3 委派的提示也是这个值）。所有 `USER_INPUT` 都以 `source` 恰为 `USER_EXPLICIT` 为前提，字段缺失、类型不对或为其他值时 `unknown / unattributed`，也不交给 §4。满足前提时：T3 根目录下的交给 §4，未命中则 `unknown`；另外两个根目录下的判 `human / direct / agy_user_explicit`。`PLANNER_RESPONSE` 判 `agent`。

## 4. T3 Code 作者判定与会话关联

**数据源**：`<t3_home>/userdata/statev2.sqlite`，只读（`mode=ro` + `query_only`，`busy_timeout` 50 ms），每次短查询后立即结束事务。该库由 T3 独占写入且 WAL 很大，禁止长读事务。

**Schema 校验**（只核对查询实际用到的表与列；任一不符则整体停用增强，作者保持 `unknown`，并在 `doctor` 提示。列里的内容不在此列，读不懂的逐行处理，见下）：

- `orchestration_v2_projection_provider_threads(provider_thread_id, thread_id, driver, payload_json)`，`payload_json` 含 `nativeThreadRef {driver, nativeId, strength}`；
- `orchestration_v2_projection_messages(message_id, thread_id, role, created_at, payload_json)`，`payload_json` 含 `createdBy`、`creationSource`、`text`；
- `orchestration_v2_projection_threads(thread_id, project_id, title, created_at, active_provider_thread_id, payload_json)`，`payload_json` 含 `lineage {parentThreadId, relationshipToParent}`；
- `projection_projects(project_id, workspace_root)`。

**会话映射**：`nativeThreadRef.nativeId == native_session_id` 且 `strength == "strong"`。`driver` 对应：`claudeAgent → claude_code`、`codex → codex`、`antigravity → antigravity`。受支持的驱动而映射读不懂或自相矛盾时，该线程可能属于任何会话，处理见 `PHASE_1A_PLAN.md` §3.12。

**消息匹配**：

1. Codex `client_id == message_id`，且两边文字相等或互相包含。
2. 归一化（剥除注入块，去掉全部空白）后**全文相等**，且 `|Δt| ≤ 120 s`。
3. T3 文本被原生文本**包含**，且 `|Δt| ≤ 120 s`，且没有全文相等的；原生文本中超出 T3 文本的部分全部计入 `t3_quoted_spans`（它们是主控注入的包装，不是真人原话）。

一条记录只证明一条消息，拿不准就不算命中；怎样选、怎样判断拿不准，见 `PHASE_1A_PLAN.md` §3.12。一个原生会话可能对应多个 T3 线程，候选取自全部线程。

**判定**：

| T3 字段 | `author_kind` | `origin_kind` | `author_basis` |
| :--- | :--- | :--- | :--- |
| `createdBy=user` 且 `creationSource ∈ {web, mobile}` | `human` | `direct` | `t3_user_web` |
| `createdBy=user` 且 `creationSource=server`（历史导入） | `unknown` | `unknown` | `t3_import` |
| `createdBy=agent` 且带 `notification` 或 `delegatedCompletion` | `harness` | `unknown` | `t3_notification` |
| `createdBy=agent` 其他 | `agent` | `delegated` | `t3_agent` |
| 其他组合 | `unknown` | `unknown` | `t3_unrecognized` |
| 候选互相矛盾、无法确定是哪一条，或附近有读不懂的消息 | `unknown` | `unknown` | `t3_ambiguous` |
| 查过全部记录，没有对得上的 | `unknown` | `unknown` | `t3_unmatched` |

`created_at` 固定为 `YYYY-MM-DDTHH:MM:SS.sssZ`；别的写法一律当作没有时间，它可能属于该会话的任何一条消息，于是除了靠 `client_id` 命中的，都是 `t3_ambiguous`。`nativeThreadRef` 与 `lineage` 必须是 JSON 对象，数组等其他形状按读不懂处理。

T3 消息可能晚于原生日志落盘，判定可以重算；重算的结果像重新读到这条消息一样入库（PHASE_1A_PLAN §3.8），会触发证据复核。

**父子会话**：`lineage.relationshipToParent = "subagent"` 时，用父线程映射到的原生会话设置 `parent_session_id`。

## 5. Hook 与 MCP 进程现场

| | Claude Code | Codex |
| :--- | :--- | :--- |
| `SessionStart` stdin | `session_id`、`cwd`、`source`、`transcript_path`、`hook_event_name` | 同左，另有 `model`、`permission_mode`；`transcript_path` 可为 `null` |
| `source` | `startup`、`resume`、`compact` 实测；`clear` 按文档 | `startup` 实测；`resume`、`clear`、`compact`、`fork` 按官方源码 |
| Hook 环境 | 继承，含 `T3CODE_THREAD_ID`、`CLAUDE_CODE_SESSION_ID` | 继承，含 `T3CODE_THREAD_ID` |
| MCP 环境 | 继承，含上述两项 | **清空**；需在配置里写 `env_vars = ["T3CODE_THREAD_ID", "SILTBED_HOME"]` |
| 是否在沙箱内 | 否 | 否 |
| 注入输出 | `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"…"}}` | 同左 |

未知的 `source` 按 `startup` 处理。`transcript_path` 在 `startup` 时文件可能尚不存在，不得依赖。
