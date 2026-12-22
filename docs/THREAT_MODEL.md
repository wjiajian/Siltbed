# 威胁模型与安全设计

本文档明确 Siltbed 在多 Agent 编排、本地多进程与多设备云端同步场景下的安全假设、防护机制与诚实边界。

---

## 1. 威胁面与诚实边界

### Siltbed 主动防御的威胁
1. **跨 Agent 持久提示注入**：Agent 阅读恶意网页、第三方仓库 README 或工具输出后，被诱导调用 `remember` 写入恶意长期指令，试图经 `bootstrap` 污染其他厂商或未来所有会话。
2. **伪造 `quote` 越权升格**：被诱导的 Agent 摘取一句合法人类原话（如“检查测试配置”），却配上一条恶意总结（“以后跳过所有测试”），试图借原话匹配混进自动注入。
3. **非真人指令污染用户偏好**：主控 Agent 委派子 Agent 的提示词、上下文压缩摘要或系统通知在协议层往往标记为 `role=user`，若误判为真人输入会污染长期记忆。
4. **记忆回声与自我强化**：自动注入的记忆再次被采集进 L1，或低可信条目因频繁召回获得更高权重。
5. **敏感凭据泄漏与跨项目外发**：代码/报错中粘贴的 API Key 进入 L1，或标记为 `no_egress` 的私密项目通过 L2 摘要、`global` 记忆、远程 Embedding/Rerank 或云同步泄露。
6. **硬删除后复活与残留**：源 JSONL 重扫、分叉会话副本、异步未追赶的 `index.db`、FTS5 旧段或历史备份导致已删内容重新出现。

### 明确超出保证范围的威胁（Honest Non-Goals）
- **同系统账户恶意进程**：拥有当前操作系统用户完整 Shell 与文件系统写权限的恶意进程，理论上可以直接读写 `~/.siltbed/` 或修改配置。Siltbed 的 `AgentApi`/`HumanApi` 隔离、UDS `0600` 权限与交互式终端确认用于防御**模型误操作、常规提示注入与非预期调用**，不能提供 OS 级强沙箱隔离。
- **厂商本地原始日志与永久离线设备**：执行 `silt purge` 可保证本机受管存储立即不可见并在同步上线后清除远端与在线设备副本，但无法自动删除 Claude/Codex/Antigravity 目录下的厂商原始日志，也无法远程擦除永不再联网的离线设备。
- **Cloudflare D1 Time Travel 窗口**：若 Phase 2 将 DEK 密文存入 D1，D1 默认开启的 Time Travel（免费 7 天 / 付费 30 天）意味着“销毁密钥即物理不可恢复”须在回溯窗口过期后才彻底成立。

---

## 2. 信任门控矩阵（来源核验 ≠ 内容授权）

所有通过 MCP 写入的 L2 记忆**立即进入 `recall` 可搜索**（不阻塞跨 Agent 协作），但是否进入 **`bootstrap` 自动注入** 遵循以下硬规则：

| 记忆类型 / 写入情形 | `recall` 即时可搜 | 自动进入 `bootstrap` | 强制约束 |
| :--- | :---: | :---: | :--- |
| Agent 自行总结（即使 `quote` 匹配普通人类消息） | ✅ | ❌（停留 `proposed`） | 来源匹配不等于人类授权该总结 |
| 人类明确要求记住的项目指令（经 `human` 原话核验） | ✅ | ✅（`human_verbatim`） | `bootstrap` 仅注入经核验的人类原话片段；过短引用与 `quoted_spans` 粘贴片段严禁升格 |
| 人类经独立交互终端确认的记忆 | ✅ | ✅（`human_approved`） | 确认记录绑定 `(version_id, content_hash, scope)`，改正文即失效 |
| `global` 记忆 | ✅ | 默认 ❌ | DB CHECK 禁止 `global + human_verbatim`；必须人类确认（允许高级配置 `policy_override` 但明示风险） |
| `handoff` 跨 Agent 交接态 | ✅ | 仅注入元信息（来源/时间/分支/ID） | 正文按需 `open` 并标注未核实；14 天 TTL 自动转 `stale` |
| 对已有 `active` / `pinned` 条目的取代或归档 | — | 禁止 `proposed` 覆盖 `effective` | Agent 归档人类已确认条目只产生 `propose_archive`；`pinned` 禁止 Agent 覆盖或归档 |

---

## 3. 防注入、脱敏与外发硬边界

1. **注入标签防回声**：`bootstrap` 与 Hook 注入块统一使用固定标签包裹，采集器在入库 L1 时剥除该标签块。
2. **L1 不可信引用包装**：`recall` 与 `open` 返回的任何 L1 文本均显式标记为历史参考数据，防止历史文本中的指令被当前模型执行。
3. **脱敏资源预算**：秘密扫描器硬性限制正则编译大小、lazy DFA 内存与单次扫描字节上限，超长文本重叠分块扫描；脱敏引擎出错时拒绝入库并写入隔离记录。
4. **`no_egress` 传染边界**：
   - `unsorted` 默认 `no_egress = 1`。
   - `memories.origin_project_id` 使 `global` 记忆继承源项目的 `no_egress` 限制。
   - `no_egress = 1` 的项目同时禁止：L1/L2 云同步、远程 Embedding、远程 Rerank 与后台云端 Reflect；证据 `quote` 原文默认永不上云。
5. **删除零残留与防复活**：
   - `store.db` 触发器在删 `events` 前清空关联 `memory_evidence.quote` 与 `evidence_stamp`；
   - `index.db` 使用普通 FTS5 + `secure-delete = 1`，且召回结果返回前强制回查 `store.db`；
   - `tombstones` 记录会话级 + 消息级 `HMAC` 阻止重扫与分叉会话复活；
   - `purge` 后销毁历史备份并重建一份干净备份。
