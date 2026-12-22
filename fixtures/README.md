# Synthetic Fixtures Policy

本目录仅存放**完全手工编写的合成测试样本**（Synthetic Fixtures），用于驱动 `siltbed-adapters` 单元测试与 CI 回归。

## 严禁事项

- 严禁提交来自 `~/.claude/`、`~/.codex/`、`~/.gemini/`、`~/.t3/` 的任何真实会话文件——**哪怕经过了人工或脚本脱敏，也禁止提交**。
- 所有文件名、仓库地址、UUID、时间戳与对话文本均须为虚构合成数据。

## Phase 0 后补充的合成样本清单

- `claude/`：正常多轮、跨文件重复 UUID、分叉会话、压缩摘要、`task-notification`、半行截断 JSONL。
- `codex/`：`.jsonl` 与 `.jsonl.zst` 压缩流、跳过超大 `custom_tool_call_output` 与加密 `reasoning`、`thread_source=subagent`。
- `antigravity/`：剥离 Harness 系统注入壳、多轮 `PLANNER_RESPONSE` 文本合并与轻量动作摘要提取。
