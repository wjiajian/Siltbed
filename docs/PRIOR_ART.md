# 先行项目对照与 Clean-Room 合规声明

**Clean-Room 声明**：Siltbed 为 **100% 独立设计、从零编写的原创 Rust 开源项目**（`MIT OR Apache-2.0`）。在架构设计阶段，我们调研了社区中若干公开的 AI 记忆系统以总结行业共性经验与反模式，但**未复制、未移植、未逐行翻译任何外部项目的源代码**。

---

## 调研参考项目与许可边界

| 项目 | 许可协议 | 启发 Siltbed 的通用设计理念 | 合规与回避边界 |
| :--- | :--- | :--- | :--- |
| **Hindsight** (*Retain / Recall-TEMPR / Reflect*) | 论文/开源 | 四路召回视角、反思沉淀分层、严格评测思维 | 首期不做重度异步 LLM 抽提与多跳图谱，先由本地基准集验证收益 |
| **Supermemory** | 商业/开源 | 真双时间（事件生效期 vs 系统获知时间）与 `supersedes` 演化链 | 本地独立 SQLite 版本链实现，无外部服务依赖 |
| **Gentleman-Programming/engram** | MIT | `topic_key` 同主题演进、`ambiguous_project` 报错、`post-compaction` 重注入、极简 core 工具面 | 坚持 Siltbed 独有的 L1 归档、`author_kind` 判定与信任门控 |
| **techtheist/engram** | MIT | Rust `rmcp` 生态可行性验证、显式否决知识节点、曝光不涨信任、乘法排序、`focus`/`noise`/`abstention` 评测维度 | Siltbed 采用 `silt mcp` 终止 MCP + UDS `/v1/*` 单一接口，不挂双协议 |
| **kenz1117/dsh-engram** | MIT | CJK Token 估算与分级递减预算打包、向量维度变更硬报错 | 独立纯函数实现 |
| **Evvvvvvvan/MemoDock** | Apache-2.0 | 字段级流式 JSONL 解析、原文内容指纹校验、取消不推进游标、同话题无答案反例评测方法 | 坚持双库分离、单写者、HMAC 墓碑与不反写厂商原生库 |
| **Patdolitse/piia-engram** | **AGPL-3.0** | `preview --as` 预览与外部配置备份账本的产品思路 | **严禁参考或移植任何代码** |
| **ly-wang19/engram** | **AGPL-3.0** | 真双时间评测方法与 CJK 词法的重要性 | **严禁参考或移植任何代码** |
| **EvolvingLMMs-Lab/engram** | **Polyform NC** | 客户端 E2EE 零知识同步与恢复助记词概念 | **严禁参考或移植任何代码**；Siltbed 索引纯本地不做云端盲索引 |
| **volcengine/OpenViking** | **AGPL-3.0**（另附 README 严禁整体重写/翻译条款） | 印证递归目录检索已被放弃；确定性渲染与正则 DFA 内存保护的通用工程常识 | **最高风险隔离：严禁复制、参考或翻译其任何代码或目录结构** |
