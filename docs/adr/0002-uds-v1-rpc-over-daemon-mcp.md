# ADR-0002: 本地通信采用 UDS `/v1/*` RPC，`memoryd` 不直接暴露 `/mcp`

- **状态**：已采纳（2026-12-22）
- **背景**：在 `silt mcp` 与 `memoryd` 的协作方式上，曾比较「`memoryd` 挂 `/mcp` + `silt mcp` 做纯转发桥」与「MCP 终止在 `silt mcp`，所有客户端共用 UDS `/v1/*`」。
- **决策**：
  1. macOS / Linux 采用 HTTP over UDS（`~/.siltbed/run/memoryd.sock`，`0600` + `peer_cred` UID 校验），不开放本地 TCP 端口，也不静默降级至 TCP；Windows 后续使用随机 loopback 端口 + 轮换 Bearer Token。
  2. `memoryd` 仅暴露 `/v1/*`（严格区分 `AgentApi` 与 `HumanApi`）；MCP 协议终止于 `silt mcp` 进程内。
- **理由**：CLI、Hook、未来 Tauri 本来就需要 `/v1/*`；`silt mcp` 独立终止协议可在 `memoryd` 未启动或重启时照常完成 `initialize` 握手，并能在 Agent 进程现场采集 `cwd`/`git remote`/env 避免 `memoryd` 触发 macOS TCC；同时在编译期保证 `siltbed-mcp` crate 无法依赖 `HumanApi`。
