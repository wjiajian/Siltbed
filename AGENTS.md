# AGENTS.md — Siltbed 仓库工程约定

给在本仓库内协作的 AI Coding Agent 的硬性约束：

1. **严格的 Crate 依赖边界**：
   - `siltbed-core`：纯领域逻辑、无任何 I/O、无数据库或网络依赖。
   - `siltbed-adapters`：只依赖 `siltbed-core`，不依赖 `rusqlite` 或 `siltbed-store`。
   - `siltbed-embed`：只依赖 `siltbed-core`；模型运行库与下载用的网络库只在这里，不得碰数据库。
   - `siltbed-reflect`：只依赖 `siltbed-core` 与 `siltbed-embed`（密钥文件与 HTTP 的公共部分）；启动本机 Agent 与请求对话接口只在这里，不得碰数据库。
   - `siltbed-store`：唯一直接依赖 `rusqlite` 的 crate；启动必须断言 SQLite >= 3.51.3。
   - `siltbed-mcp`：仅依赖 `siltbed-core` 与 `siltbed-api` 中的 `AgentApi`，**禁止引入 `HumanApi`**（审批、锁定、硬删除在编译期对 MCP 不可见）。
   - `siltbed-app`：桌面客户端的逻辑，只依赖 `siltbed-core`、`siltbed-rpc`、`siltbed-human-api`，不得依赖 Tauri、store、daemon、embed、adapters（测试除外）；`siltbed-mcp` 不得依赖它。
   - `apps/desktop`：独立的 Cargo 工作区。根工作区的构建与检查不得需要 Tauri 或 Node。
2. **禁止在初始化阶段编造假工具或假数据**：
   - 未实现的 MCP 工具不得提前注册到 `tools/list`。
   - 未实现的 CLI 子命令必须明确返回未实现错误，不得伪造成功输出。
3. **测试隔离红线**：
   - 严禁在测试中创建或读写 `~/.siltbed`、`~/.claude`、`~/.codex`、`~/.gemini`、`~/.t3`。
   - UDS 相关测试必须使用短路径临时目录（macOS UDS 路径上限约 104 字节），通过 `SILTBED_HOME` 注入。
4. **Schema 迁移纪律**：
   - 在首个真实用户数据入库前，`crates/siltbed-store/migrations/0001_init.sql` 可原地修订；一旦进入实际使用，仅允许追加新版本号迁移脚本（由 `PRAGMA user_version` 驱动）。
   - `index.db` 不做原地迁移，版本或 `store_epoch` 不符即全量重建。
5. **代码卫生与合规**：
   - 严禁从 AGPL / Polyform NC 等受限许可项目复制或翻译代码（见 `docs/PRIOR_ART.md`）。
   - 任何改动提交前必须通过：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
   - 改动 `apps/desktop`、`crates/siltbed-app` 或它们用到的接口时，还要通过 `bash apps/desktop/check.sh`。

# Project conventions

1. For every agent working in this repository.
2. Reply me with simple chinese.

## PR instructions

1. Title format: use conventional commit messages.
2. Use English to write PR title and descriptions.
3. If you are codex, add prefix for branches like codex/.....; claude/pi/dsh/cursor do like this.
