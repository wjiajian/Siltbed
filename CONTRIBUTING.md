# Contributing to Siltbed

感谢你关注 **Siltbed**！本项目特别欢迎为更多 AI Coding Agent / 客户端贡献日志适配器（`TranscriptAdapter`）。

## 许可协议

向本项目提交的任何 Contribution 默认按与主仓库一致的 **`MIT OR Apache-2.0`** 双许可发布，不设 CLA。  
新增第三方依赖必须通过根目录 `deny.toml` 的许可检查（不允许引入 AGPL / GPL / 非商业许可依赖）。

## 数据隐私与 Clean-Room 红线

1. **严禁提交任何真实对话日志或“脱敏后的真实用户会话”**：
   - `fixtures/` 目录下仅接受**完全手工构造的合成样本**（synthetic fixtures），用于覆盖边界格式、分叉会话、压缩文件、剥壳与作者分类。
   - 真实个人查询评测集必须放在本机 `~/.siltbed/evals/`，绝不进入 Git 仓库。
2. **严禁复制或翻译非兼容许可项目代码**：详见 [docs/PRIOR_ART.md](docs/PRIOR_ART.md)。

## 贡献新 Agent 适配器流程

所有适配器统一放在 `crates/siltbed-adapters/src/` 下，每家一个模块（`<provider>.rs`，测试在 `<provider>/tests.rs`），不按厂商拆独立 crate。先把实测到的格式写进 [docs/VENDOR_FORMATS.md](docs/VENDOR_FORMATS.md)，再写代码：

1. 实现 `siltbed_adapters::TranscriptAdapter`（只做无数据库依赖的流式解析与字段映射，输出规范化中间事件与 `vendor_meta` 白名单）。逐行读取、分批、游标与续读由共用的 `reader` 负责，厂商模块只实现 `LineParser`。
2. 为该适配器补充手工合成样本与单元测试，覆盖：
   - 正常多轮问答与轻量 Tool 动作摘要提取；
   - 跳过大段 `tool_output` / `reasoning` 的流式内存约束；
   - 半行截断 JSONL 容错；
   - `author_kind` 区分（真人、子 Agent、压缩摘要、未知降级）；
   - 幂等去重键稳定性（含同一会话内合法重复消息如连续两句“继续”）。
3. 在 `crates/siltbed-adapters/src/lib.rs` 中导出，并更新文档。

## 本地提交前检查

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

测试不得读写 `~/.siltbed/`、`~/.claude/`、`~/.codex/` 等真实用户目录，必须使用 `SILTBED_HOME` 指向临时目录。
