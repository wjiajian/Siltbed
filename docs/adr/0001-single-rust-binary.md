# ADR-0001: 纯 Rust 单二进制交付（含 `silt mcp`）

- **状态**：已采纳（2026-12-22）
- **背景**：初版曾考虑使用 TypeScript 编写薄 MCP 层、Rust 编写核心与未来 Tauri 客户端。但实测发现 macOS 桌面客户端/`launchd` 环境下 `node` 常位于 `nvm` 路径，易出现路径失效、版本漂移与双语言 Schema 同步负担；同时官方 Rust MCP SDK `rmcp`（3.16）已稳定支持 `server`、`macros`、`transport-io`。
- **决策**：采用纯 Rust 2024 单二进制 `silt` 统一提供 `daemon`、`mcp`、`hook`、`doctor` 与人类管理 CLI，内置 SQLite ≥ 3.51.3 与 `zstd` 解码。
- **后果**：零外部运行时依赖、极低内存占用、单源强类型契约、未来 Tauri 桌面端可直接复用 `siltbed-api` / `siltbed-core`。
