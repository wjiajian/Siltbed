# ADR-0004: 信任门控与双版本指针（`head` vs `effective`）

- **状态**：已采纳（2026-12-22）
- **背景**：恶意网页或仓库内容可诱导 Agent 写入恶意长期记忆，甚至借合法人类原话包装恶意总结（`quote`-spoofing）；此外，若记忆表仅保留单一最新指针，Agent 新提交的 `proposed` 修改会把人类已确认的 `active` 记忆挤出自动注入。
- **决策**：
  1. 严格分离“即时可搜索（`recall`）”与“自动注入上下文（`bootstrap`）”。
  2. `memories` 表同时维护 `head_version_id`（最新提议/版本）与 `effective_version_id`（当前已获授权进入 `bootstrap` 的生效版本），并记录 `effective_basis`。
  3. `global` 记忆在数据库 CHECK 层禁止 `human_verbatim`，默认必须经人类独立交互确认；`stance=rejected`（被否决的知识方案）与 `head_state=dismissed`（被驳回的记忆提议）正交分离。
- **后果**：在不阻塞跨 Agent 实时协作的前提下，封堵跨 Agent 持久提示注入与未审覆盖。
