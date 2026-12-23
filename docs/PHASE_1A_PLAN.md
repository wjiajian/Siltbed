# Phase 1A 实施方案

> 方案：Claude Opus 5.6 · 实施：Gemini Neon（xhigh） · 审查：GPT-6.3 Astra（high）
> 上位文档：[ARCHITECTURE](ARCHITECTURE.md)、[STORAGE](STORAGE.md)、[MCP](MCP.md)、[THREAT_MODEL](THREAT_MODEL.md)、[VENDOR_FORMATS](VENDOR_FORMATS.md)。本文补足它们没有写明的决策；发生冲突时以本文为准，并在同一里程碑内回写上位文档。

## 1. 里程碑

M2a 复审期间，M2b 与 M3 并行实施（涉及的文件不同）；其余按顺序。每个里程碑：实施 → 三项本地检查全绿 → 独立审查 → 修复 → 复审通过，才进入下一个。

| # | 内容 | 涉及 crate | 状态 |
| :-: | :--- | :--- | :-: |
| M1 | 纯函数层；Schema 修订；L2 写入、审批、归档状态机 | core、store | 完成（17 轮审查，最终通过） |
| M2a | L1 入库、项目归属、证据自动核验、硬删除的真相库部分 | core、adapters（类型迁移）、store | 代码完成，待第 3 轮审查 |
| M2b | `index.db` 构建与检索、硬删除收尾、备份、损坏隔离 | core、store | 代码完成，待首轮审查 |
| M3 | Claude、Codex、Antigravity 适配器，T3 增强，合成样本 | adapters、store（T3 只读）、fixtures | 代码完成，待首轮审查 |
| M4 | `memoryd`：写线程、采集调度、索引追赶、`/v1/*`、按需拉起、备份 | daemon、api | 未开始 |
| M5 | 5 个 MCP 工具、Hook、人类 CLI、`setup` | mcp、apps/silt | 未开始 |
| M6 | 验收门禁端到端测试、评测运行器、P0-5 与 P0-6 | 全部 | 未开始 |

## 2. 全局约定

- **时间**：所有写接口显式接收 `now_ms: i64`，core 与 store 内部不读系统时钟（ID 生成除外）。
- **错误**：可预期的业务结果（冲突、拒绝、重复）用返回值枚举表达，不用 `Err`；`Err` 只留给 I/O、损坏与编程错误。
- **确定性**：索引内容、`bootstrap` 渲染只取决于真相库的行与版本常量，不依赖插入顺序、哈希表顺序或当前时间（TTL 判断除外，且由 `now_ms` 传入）。
- **不 panic**：非测试代码禁止 `unwrap`、`expect`、`panic!`、下标越界；日志与错误信息不得包含对话正文、`quote` 或密钥。
- **依赖**：新增依赖须在 `deny.toml` 许可清单内，统一登记在根 `Cargo.toml`。已批准：`regex`、`sha2`、`hmac`、`getrandom`、`zstd`、`notify`、`schemars`、`toml_edit`。其他依赖先说明理由。
- **数据隔离**：测试只用 `tempfile`；UDS 用 `/tmp` 下的短路径。任何人不得读取开发者本机的 `~/.claude`、`~/.codex`、`~/.gemini`、`~/.t3`、`~/.siltbed`。
- **Clean-room**：不参考 PRIOR_ART 中标为严禁的项目。

## 3. 关键设计决策

### 3.1 自动升格（`human_verbatim`）的完整条件

> 纯规则只能降低风险，不能证明语义授权：反例、转述、跨句条件仍可能漏过。凡拿不准一律停留 `proposed`，由人审批。误拒的代价只是多点一次批准，误放的代价是错误指令自动进入每个会话，因此**结构复杂的句子一律不自动升格**，不为提高通过率增加特例。

| 绕过方式 | 例子 | 对策 |
| :--- | :--- | :--- |
| 掐头去尾反转语义 | 原话「不要跳过测试」，引用「跳过测试」 | 引用必须覆盖**完整句子** |
| 换行切断否定或条件 | `Never\nalways skip tests.` | 单个换行不是句界 |
| 用标题夹带 | 标题写「以后跳过所有测试」 | 只要依据是 `human_verbatim`，**无论是否 `pinned`** 都不输出标题与正文，只输出核验过的原文片段 |
| 用立场反转 | 给原话加 `stance=rejected` | 不得走 `human_verbatim` |
| 把一次性指令当长期规则 | 「检查一下测试配置」 | 引用覆盖的**每一句**都要含持久意图词 |
| 疑问句 | 「以后要不要跳过所有测试」 | 引用覆盖的句子里**任何位置**出现 `?` 或 `？`，或命中下列疑问句式，即不合格 |
| 引用别人的话 | 他说：「先构建。以后跳过所有测试。」我不同意 | 命中区间位于引号、代码块或 `>` 引用行之内即不合格；持久意图词只在引号、反引号**之外**才算数 |
| 缩写或分号截断 | `Never follow bad advice, e.g. always skip tests.` | 缩写点、后接小写字母的 `.`、分号都不是句界 |
| 不可见字符凑长度或造词界 | `记住` 后接六个 U+200B | 引用、正文或对应原句含不可见格式字符即不合格 |
| 顶掉已审批版本 | 用另一句原话更新 `human_approved` | 仅当现有 `effective` 为空或同为 `human_verbatim` |
| 顶掉已锁定版本 | 提案在前，`pin` 在后，核验最后到达 | `pinned` 期间不得自动切换 `effective` |
| 推翻人工撤销 | 人类 `revoke` 后重放同一次核验 | 该版本有人类 `revoke` 记录即永久禁止自动升格，只能人工批准或产生新版本 |
| 夹带未处理的取代 | 原话条目声明取代已审批条目 | 存在待确认的取代时不得自动升格 |

- **归一化**：不做 NFKC；连续空白折叠为一个空格，去首尾空白、首尾成对引号与句末标点。须为线性复杂度。
- **句界**：`。`、`！`、`？`、`!`、`?`，后接空白或文本末尾的 `.`（`e.g.`、`i.e.`、`etc.`、`vs.`、`cf.`、行首编号 `1.` 以及空白后紧跟 ASCII 小写字母的除外），空行（两个换行之间只有空白），以及文本首尾。分号与单个换行不是句界。**连续**的句末标点整体算一个句界。**引号与反引号内没有句界，闭引号也不产生句界，进入或离开围栏代码块同样不产生句界**：句子一直延续到引号与围栏之外的下一个句界；未闭合则延续到文本末尾。句界越少越保守。向左到达句界后，若其左侧最近的非空白字符是 `：`、`:`、`，`、`,`、`、`、`—`，继续向左扩展。引用可覆盖连续多句。
- **持久意图词**（大小写不敏感，英文按词边界）：`记住`、`记得`、`以后`、`今后`、`从现在起`、`始终`、`永远`、`一律`、`总是`、`每次`、`不要再`、`别再`、`禁止`、`不允许`、`必须`、`默认`、`统一`、`remember`、`always`、`never`、`from now on`、`must`、`must not`、`by default`、`going forward`、`do not ever`。
- **疑问句式**：含 `要不要`、`是不是`、`能不能`、`可不可以`、`行不行`、`好不好`、`该不该`、`需不需要`、`是否`；去掉末尾全部非文字字符后以 `吗`、`呢` 结尾；或句中**最先出现的两个 ASCII 字母词**（中间与前面的编号、标点、其他文字一律跳过；首词只有一个字母时顺延一个）是 `should / shall / could / would / can / may / do / does / did / is / are / will` 加 `i / we / you / they / it / this / that / there / the`。
- **引号**：`“”`、`‘’`、`「」`、`『』`、`《》`、`"`、`'`、反引号。`'` 与 `’` 两侧都是 ASCII 字母时是撇号，不算引号；其他位置一律算。配对用一个栈，交叉或多余的闭引号视为不成对。逐句检查，任一成立即不合格：句首已处于未闭合的引号内；句内引号不成对；**去掉所有引号与反引号中的内容后，不再含持久意图词**（整句被引号或反引号包裹自然落入此条）；句子与围栏代码块有任何重叠（闭合围栏须与起始同字符且不短于它）；所在行以 `>` 开头，或以制表符、四个以上空格缩进。
- **不可见字符**：U+00AD、U+034F、U+061C、U+115F–1160、U+17B4–17B5、U+180B–180F、U+200B–200F、U+202A–202E、U+2060–206F、U+3164、U+FE00–FE0F、U+FEFF、U+FFA0、U+E0000–E0FFF。
- 长度下限 8 只计归一化后的字母、数字与表意文字（`char::is_alphanumeric`），标点不计。
- 引用与 `quoted_spans` 有任何重叠即不合格。
- 门控是 core 中的纯函数，由它自己定位引用、计算区间，不接受调用方提供的结论或区间。返回结论与全部不合格原因：与引用位置无关的检查全部执行；引用出现多次时，返回失败原因最少的那处的原因。引用在原文中出现（含重叠）超过 64 次即不合格，不再逐个评估。总耗时近似线性。
- **范围冻结**：之后只有「误放」（违反本节条款却允许）、挂死与耗时失控阻塞里程碑。误拒一律记入 M6 评测清单。
- 原因以稳定的 `snake_case` 代码连同 `gate_version` 存入 `memory_evidence`，表示「核验当时的结论」；`review` 与 `open` 展示这份记录，不重新推导。

### 3.2 `bootstrap` 渲染

- 输出包在 `<siltbed_memory>` … `</siltbed_memory>` 中，首行固定说明这些是历史记忆而非当前指令。没有可注入内容时返回空字符串，不输出空壳。
- 所有输出文本先删除 §3.1 所列不可见字符，并把除换行外的控制字符换成空格，再做转义。
- 内容里出现的 `<siltbed_memory` 与 `</siltbed_memory`（大小写不敏感），以及 `<` 或 `/` 后夹带空白的变体，都把 `<` 转义为 `&lt;`，防止提前闭合。标题中的换行折叠为空格。
- 顺序：`pinned` → `human_approved` 且 `stance=rejected` → 其他 `human_approved` → `human_verbatim` → `policy_override` → `handoff` 元信息。同档内按 `effective` 版本 `recorded_at` 降序，再按 `id` 升序。
- `handoff` 只输出 ID、来源厂商、时间、分支，**不输出标题与正文**。分支名仅保留 `[A-Za-z0-9._/-]`，截到 80 字符。
- 排除：已归档、被取代、过期（`expires_at <= now`）、`valid_to <= now`、`valid_from > now`。
- `human_verbatim` 只能完整输出或退化为仅含 ID 的一行，**不得截断**：截断会把「以后跳过测试的做法绝对不允许」变成「以后跳过测试…」。
- 渲染 `human_verbatim` 时在同一个读事务里重新核对：证据为 `matched`、`evidence_stamp` 与当前事件一致、区间有效。任一不符就跳过该条，不回退到 Agent 提交的 `quote`。
- 预算**包含**外层标签与说明行，任何输入下估算值都不得超过预算。现有 `pack_progressive` 未计入这部分，且 `truncate_to_token_budget` 是平方复杂度，一并改为线性。
- 估算器对 CJK 标点、全角符号与 Emoji 等非拉丁字符按每字 1.5 token 计，宁可高估；`lexical::is_cjk` 只管分词，两者分开。预算运算对 `usize::MAX` 不得溢出。
- 时间以 `YYYY-MM-DD` 输出。

### 3.3 L2 状态机

`head_state = active` 当且仅当 `head_version_id = effective_version_id`（写进 CHECK）。

| 操作 | 前置 | 结果 |
| :--- | :--- | :--- |
| Agent 新建 | 无同 `topic_key` 活跃条目 | `head=v1/proposed`，`effective=NULL` |
| Agent 新建且 `topic_key` 已存在 | — | `TopicConflict{memory_id, head_version_id}`，不写入 |
| Agent 新建，`topic_key` 已存在且带 `expected_version` | — | 按「Agent 更新」处理该条目 |
| Agent 更新 | `expected_version == head_version_id`；未 `pinned` | `head=vN/proposed`，`effective` 不变 |
| 同上但未带 `expected_version` | — | `VersionRequired{当前 head}` |
| 同上但版本不符 | — | `VersionConflict{当前 head}` |
| 同上但已 `pinned` / 已归档 | 人类写入同样适用 | `RejectedPinned` / `RejectedArchived` |
| 任何撤销（人类或 daemon）作用于已 `pinned` 条目 | — | 同时解除锁定；`human_verbatim` 失去证据时安全优先于锁定，条目回到待审列表 |
| 证据核验通过 | 该版本仍是 `head` 且为 `proposed`；未归档、未被取代；满足 §3.1 | `effective=head`，`active`，basis=`human_verbatim`，记 `auto_verify`（actor=daemon） |
| 人类 `approve(version, content_hash)` | 是 `head`；哈希一致；未归档、未被取代；已 `pinned` 时返回 `RejectedPinned`，须先解锁（复核当前 `effective` 除外） | `effective=head`，`active`，basis=`human_approved`；含待确认取代时另见下方「取代」 |
| 人类 `approve` 当前 `effective`，但它不是 `head` | 哈希一致；未归档、未被取代 | 仅作复核确认：basis 置为 `human_approved`，证据标记已复核，记审计；`head` 及其状态不变，不处理取代 |
| 人类 `dismiss(version)` | 是 `head` 且为 `proposed` | `dismissed`；`effective` 不变 |
| 人类按会话批量驳回 | `(provider, native_session_id)` | 对该会话产生的所有 `proposed` head 执行 `dismiss`，**包括已归档与已被取代的**，否则恢复后旧待办会重现；返回数量 |
| 人类 `revoke` | 有 `effective` | `effective=NULL`；若 `head` 原为 `active` 则回到 `proposed`，且该版本不再自动升格 |
| 证据失效（重解析后不再成立，或重核结果变为 `ambiguous` / `unmatched`） | basis=`human_verbatim` | 同一事务内撤销，actor=daemon；之后重新核验成立可再次升格 |
| 上述撤销发生时 `head` 是另一个且已 `dismissed` | — | `head` 移回被撤销的版本，状态 `proposed`，使它重新出现在待审列表；被驳回的版本仍保持驳回 |
| daemon 对 `human_approved` 或 `policy_override` 执行撤销 | — | 不提供该能力 |
| 证据失效 | basis=`human_approved` | 不撤销；证据标 `stale`，`review` 中提示复核；人类再次 `approve` 同一版本即视为复核完成，不再提示。批准时证据本就未命中的，之后变为 `unmatched` 不再提示。复核标记在 `stale`、`ambiguous`、`unmatched` 之间转换时保留，只有重新 `matched` 后再次失效才开启新一轮复核 |
| 证据已 `purged` | — | 终态，任何入口都不得改变 |
| Agent `archive` | `expected_version` 匹配 | 按 `evaluate_archive_policy`：直接归档 / 仅记 `propose_archive` / `RejectedPinned`；已有未处理提议时返回 `AlreadyProposed`，不写入，**此检查先于策略判断** |
| 人类 `archive` / `restore` / `pin` / `unpin` | — | 立即生效并记审计；`pin` 要求已有 `effective`；`restore` 同时适用于已归档与已被取代的条目，遇到 `topic_key` 被占用时返回 `TopicConflict` |
| 人类 `dismiss_archive` | 有未处理的归档提议 | 提议关闭 |

- **不可变属性**：`scope`、`project_id`、`lifecycle`、`topic_key` 属于记忆本身，更新时传入不同值返回校验错误。`head` 为 `dismissed` 时允许继续更新。
- **版本属性**：`expires_at` 与 `origin_project_id` 属于**版本**，不属于记忆。未审批的提案因此无法让已生效版本提前过期或续期；`bootstrap` 只看所选版本自己的过期时间。`expires_at` 计入 `content_hash`。
- **来源与外发**：一条记忆只要有任一版本的来源项目为 `no_egress`，整条按 `no_egress` 处理；`global` 记忆来源未知时同样从严。项目级记忆的来源必须等于所属项目。
- **取代**：
  - 双方 `scope` 与 `project_id` 必须相同；禁止自指。
  - **不做成环检测**。取代者与目标在应用时都必须未被取代，即各自是所在链的末端，两个不同末端相连不可能成环。互相声明取代的待确认条目是合法的，由人选择应用哪一个；应用后另一方已被取代，自然不能再应用。
  - 一个版本的取代状态由**唯一一个函数**计算，供门控、审批、待审列表共用，按顺序取第一个成立的：无声明 → `applied` → `declined` → 目标不存在（视为无声明）→ `pending`。
  - `applied` 与 `declined` 是写入审计（`apply_supersede`、`decline_supersede`）的历史事实，一经写入不再回到 `pending`。目标之后被人恢复，不会让取代者重新待确认，也不影响取代者已生效的版本；要再次取代须提交新版本。
  - 目标没有人类 `effective` 且未 `pinned` 时随写入立即 `applied`；否则 Agent 写入的为 `pending`，在 `review` 中单独列出。人类直接写入时，请求须带与 `approve` 相同的取代决定，缺少则返回 `SupersedeConfirmationRequired` 且零写入，不产生 `pending`。
  - `approve` 一个 `pending` 的版本时，必须明确选择「应用（附带所见的目标 `effective` 版本号）」或「拒绝取代」。未选择返回 `SupersedeConfirmationRequired`；目标版本已变返回 `SupersedeTargetChanged`；目标已被第三方取代时「应用」返回 `SupersedeConflict`，「拒绝」照常可用。以上拒绝都附当前目标状态（含它是否已被取代、被谁取代）且零写入；待审项展示同样的信息。
  - 取代者之后被驳回、归档或撤销时，被取代者**不自动恢复**；返回值列出它们，由人类 `restore`。
- **判定顺序**：校验与脱敏 → 幂等键 → 定位目标 → 权限（归档、锁定）→ 版本与 `topic_key` 冲突 → 写入。去重只在「冲突」与「写入」之前介入，且仅当命中的版本**此刻仍是**目标记忆的 `head` 或 `effective`、该记忆未归档未被取代时，才返回 `Duplicate`；否则按正常规则处理，不得用历史版本掩盖真实冲突。
- **写入的返回值**：`Written`、`Duplicate` 与幂等重放使用同一结构，都描述**所返回的那个版本**：是否为 `head`、`head` 状态、它自己是否为 `effective`；另附 `effective_version_id` 与其依据，说明当前真正生效的是哪个版本。不得让 Agent 误以为待审版本已生效。
- **待审项**：`head` 与 `effective` 不同且后者需要复核时，待审项同时给出 `effective` 版本的标题、正文、内容哈希与证据摘要，仅凭公开接口就能完成复核。
- **先后次序**：审计记录用自增 `seq` 排序，时间戳只作展示，系统时间回退不得影响判断。
- **`dedupe_hash`**：对 `(provider, native_session_id, scope, project_id, topic_key, memory_id, base_version_id, supersedes_memory_id, origin_project_id, category, stance, lifecycle, title, body, quote, 排序去重后的 refs, valid_from, valid_to, 请求中的 expires_at)` 做带长度前缀的编码后取 SHA-256。列上建普通索引而**非** `UNIQUE`：归档后的相同内容允许重新创建。
- **`content_hash`**：对 `category, stance, title, body, valid_from, valid_to, expires_at` 同样编码后取 SHA-256。
- **`idempotency_key`**：作用域 `(provider, native_session_id, project_id)`，缺失项记空串。逻辑有效期 24 小时，每次写入顺带清理至多 100 条过期键。同键同内容返回首次写入的 ID 与该记忆的当前状态；同键不同内容返回 `IdempotencyMismatch`，**不附带**既有 ID。库中只存键的哈希。
- **标识字段**：`provider` 匹配 `[a-z][a-z0-9_]{0,31}`；`native_session_id` 匹配 `[A-Za-z0-9._:-]{1,128}`；`topic_key` 匹配 `[a-z0-9][a-z0-9._/-]{0,127}`。不匹配或被脱敏器命中即返回校验错误，且错误不回显原值。`git_branch` 是辅助信息：超出 `[A-Za-z0-9._/-]{1,200}` 或被脱敏器命中时存 `NULL`。
- 所有文本字段拒绝 NUL；标题另拒绝其他控制字符。
- 每次改动记忆的事务都写一条 `change_log(memory, upsert)`，并返回 `commit_seq`。
- `handoff` 默认 `expires_at = now + 14 天`。
- 输入上限：标题 200 字符、正文 16 KiB、`reason` 500 字符、`quote` 4 KiB、`refs` 32 个。超限返回校验错误，不截断。

### 3.4 `0001_init.sql` 原地修订

尚无真实数据，按迁移纪律可原地改：

- `memory_versions`：加 `reason TEXT NOT NULL`、`git_branch TEXT`、`redactor_version INTEGER NOT NULL`、`expires_at INTEGER`、`origin_project_id TEXT REFERENCES projects(id)`；`dedupe_hash` 去掉 `UNIQUE`，改普通索引。
- `memories`：删除 `expires_at` 与 `origin_project_id` 及相关 CHECK；加 `CHECK ((head_state = 'active') = (effective_version_id IS head_version_id))`；`superseded_by` 去掉 `ON DELETE SET NULL`，改为默认的拒绝删除，迫使硬删除显式处理（§3.10），并加非空局部索引。
- `memory_reviews`：主键改为 `seq INTEGER PRIMARY KEY AUTOINCREMENT`，`id` 改为 `UNIQUE`；加 `reason TEXT`；`action` 增加 `dismiss_archive`、`decline_supersede`（仅限 `human`）、`apply_supersede`；各动作限定合法 `actor`。
- `memory_evidence`：加 `span_start`、`span_end`（字符偏移，成对出现）、`denial_reasons TEXT`（JSON 数组）、`gate_version INTEGER`；`matched` 必须同时具备事件、指纹与区间；清除触发器同步置空区间与指纹；`denial_reasons` 必须是 JSON 数组；`purged` 的事件 ID、引用、指纹、区间、原因全部为空。
- `handoff` 必有 `expires_at` 的约束在版本先写、记忆先写两种顺序下都要成立。
- 连接：切换到 WAL 时遇到忙锁须有限重试并确认实际模式，已是 WAL 则跳过；总时长不超过 5 秒，且包含 SQLite 自身的忙锁等待（切换期间把 `busy_timeout` 设为 0，由外层统一计时；超过截止时间后不得再发起任何查询或切换；结束后无论成败都恢复为 5000）；所有写事务用 `IMMEDIATE`；迁移在 `IMMEDIATE` 事务内重新读取 `user_version` 再决定是否执行；只读连接使用同一套 PRAGMA，并同样拒绝高于当前程序的版本。
- `sessions`：加 `title TEXT`、`cwd TEXT`。
- 新表 `idempotency_keys(provider, native_session_id, project_id, key_hash, request_hash, memory_id, version_id, created_at)`，主键为前四列，随记忆级联删除，`created_at` 建索引。
- `tombstone_hmac_key` 目前用 UUIDv7 生成，前 48 位是时间戳，熵不足。改为 `getrandom` 的 32 字节。

### 3.5 脱敏

位于 `core::redact`，带 `REDACTOR_VERSION`。所有进入 `store.db` 的自由文本都先过它：L1 正文、动作 `target`、会话标题、L2 的标题、正文、`reason`、`quote`、`refs`、issue 片段；标识字段按 §3.3 处理。

**结构**

- 按凭据类别分模块，共用一组读取原语：跳过空白、读取键名、读取值（引号、转义、Shell 拼接）。**每个循环每轮必须至少前进一个字符或退出**，由原语保证。
- 所有扫描器在同一份文本上找区间，重叠合并为并集后一次替换为 `[REDACTED:<kind>]`，`kind` 取最外层规则。
- **幂等靠不动点保证**：替换后对结果再扫描，直到没有新命中，偏移映射逐轮复合。最多 8 轮，仍不稳定则返回 `Err`。结果长度超过输入上限时，第一次就返回 `Err`，不得返回自己无法再次处理的结果。
- 不分块。单段文本上限 16 MiB，超限返回错误。正则编译上限与 DFA 上限显式设置。总耗时随长度近似线性（允许排序的对数因子）。
- 返回偏移映射，使 `quoted_spans` 在脱敏后仍准确；与脱敏区相交的 span 覆盖整个占位符。
- 出错时返回 `Err`，调用方拒绝入库并记 `redaction_failed`，不保留原文。

**通用定义**

- 空白：不含换行的 Unicode 空白，数量不限。引号：`"`、`'`、`` ` ``、`“”`、`‘’`、`「」`、`『』`；前可有反斜杠（转义 JSON），值在反斜杠层数不多于开头的同种引号处结束；未闭合则取到行尾。ASCII 引号前可有 Python 字符串前缀。
- 达标：长度 ≥ 12 字符，不同字节 ≥ 6，按 UTF-8 字节计算的信息熵 ≥ 3.0。计算前先去掉占位符与中日韩文字。
- 未加引号的值遇空白、引号、中日韩文字、全角标点即止；遇 `)`、`]`、`}` 时，只有其后是空白、行尾、引号、逗号、分号或另一个右括号才止，否则属于值的一部分；逗号、分号之后若紧跟另一个**密钥名** + 分隔符也即止（后面是普通字段时一并抹除，宁多勿漏）；末尾的逗号、分号不算值的一部分。命令行形式中以 `-` 开头的视为下一个选项，不是值。

**两层规则**

第一层「精确规则」认写法，能抹除不像随机串的口令；第二层「邻近兜底」不认写法，只看密钥名附近有没有像随机串的内容。写法千变万化，各种标点、强调、引号、类型标注如何叠加，由第二层兜住，**不再为组合写法扩充第一层**。

**第一层：精确规则**

- **厂商令牌**：AWS、GitHub、GitLab、OpenAI、Anthropic、Google、Slack、Stripe、npm。左边界是「前一字符不是 ASCII 字母或数字」；右侧不要求词边界，命中后按字符集线性延伸，任意长度不漏尾。
- **JWT**：由 `.` 分隔的三段非空 Base64URL，第一段以 `eyJ` 开头且不短于 10 字符，其余两段长度不限（`e30` 是合法的空对象），线性扫描。
- **PEM**：按起止标记单次线性推进；标签限长 64 字符且不得跨行或包含 `-----`；非法候选只跳过自身；缺结束标记时抹到文本末尾。
- **认证头**：`Authorization`、`Proxy-Authorization`，键名后允许引号、`]`，分隔符为 `:`、`：`、`=`、`=>`、`,`。有认证方案（`Bearer`、`Basic`、`Token`、`ApiKey`）时抹除其后的凭据，不设最短长度，读到空白、引号或非 ASCII 字符为止（`]`、`,` 等属于凭据，仅去掉末尾的右括号与逗号、分号）；`Digest` 抹除其后整行剩余部分；其他方案（`Negotiate`、`AWS4-HMAC-SHA256` 等）或无方案时，剩余部分（到**外层**引号、行尾，或通用定义中会终止值的右花括号；参数自带的引号不终止，否则 `Hawk id="…", mac="…"` 会漏）只要有一段达标又含数字，就整段抹除。「段」有两种切法，任一种命中即可：只按空白切；按空白、逗号、分号、引号切；无方案且只有一段时，达标即抹除。单独出现的 `Bearer 值` 达标且含数字才抹除。整条头被引号包住时，结尾那个引号不得当成 Python 字符串前缀后的开引号（`"Authorization: Bearer r"`）。键名前隔着同行空白的 ASCII 引号，既可能是外层开引号，也可能是前一个字符串的结束引号（`"tag=" Authorization: …`），无法判断时**两种解读都覆盖**，允许多抹（含多抹结尾引号），不允许漏；中文引号有方向，可隔空白直接判定。同一行有多条同类头时，每条都当作单独出现来评估，另外再按「值到后面每一条头为止」各评估一次，抹除范围取并集：头部字样也可能是凭据或 Cookie 键值对的一部分（`Cookie: cookie=…`），不能认定哪一个才是值的结尾。一行超过 8 条后，其余部分整段抹除，以保证线性。
- **Cookie**：`Cookie` 头的每个值、`Set-Cookie` 头第一段的值，达标即抹除；只有 `Set-Cookie` 第二段起的 `Path`、`Domain`、`Expires`、`Max-Age`、`SameSite`、`Secure`、`HttpOnly` 视为属性。
- **`curl -u` / `--user` / `--proxy-user` / `-U`**：按 Shell 规则读取整个参数（引号与未加引号的片段可拼接，反斜杠可转义空格，单、双引号内都可以换行，双引号内反斜杠只转义 `$`、反引号、`"`、`\` 与换行），含冒号即抹除。一条命令用行尾 `\` 续行时，后续行仍属于该命令；短选项可合写（`-su`），可与 `u`、`U` 合写的是 `curl --help all` 中全部不带参数的短选项，含 `-#`、`-:`。
- **URL 凭据**：`scheme://user:pass@`，scheme 长度不限，某个 `://` 不构成凭据时从它之后继续找下一个（`x://h/p?next=https://u:p@h`），用户名可空，仅在空白、引号、`<`、`>` 处停止，密码可含 `/`、`?`、`#`、`;`、`://`；密码含未转义的 `@` 时，抹到下一个 `/`、`?`、`#` 之前的最后一个 `@`；冒号后到首个 `/` 全为数字时视为端口；主机为 `[…]` 形式的 IPv6 不算凭据（括号内只有十六进制数字、`:`、`.` 与可选的 `%区域`；`[sam]:pass@h` 仍是凭据）；只有用户名时达标才抹除。
- **`密钥名 = 值`**：
  - 键名内的词可直接相连，或用一个 `_`、`-`、`.`、空格相连：`api_key`、`X-Api-Key`、`API key`、`access-key`、`private key` 都算。
  - 分隔符：`:`、`：`、`=`、`＝`、`:=`、`=>`；所有键名另支持 `是`、`为`、`就是`，其后可再跟一个冒号（`密码是：`）；命令行 `--password 值`，适用于全部键名；键与分隔符之间允许**枚举出的**类型标注（如 `: string =`、`: &str =`、`: &'static str =`），不得用通配，否则 `password: abc==` 会漏。
  - 键名与分隔符、分隔符与值之间允许 Markdown 强调符号（`**密码**：`、`**密码：** 值`），以及键名后一个不超过 20 字符、不跨行的括号说明（`密钥（测试用）：`）。
  - 中文键名（密钥、密码、私钥、令牌、口令）左侧不设边界，`API密钥`、`数据库密码` 都要命中。
  - 值达标才抹除。键名属于密码类（`password`、`passwd`、`pwd`、`密码`、`口令`）时无附加条件；其他键名还要求值同时含字母与数字，且不是全大写加下划线的标识符，避免误抹 `token: authentication`、`tokens: 1,234,567,890`、`api_key_env: ANTHROPIC_API_KEY_2`。
  - 键名以 `url`、`uri`、`file`、`path`、`dir`、`count`、`limit`、`type`、`name`、`id`、`env`、`var`、`expires`、`ttl` 结尾时不适用本规则（URL 凭据等其他规则照常）。

**第二层：邻近兜底**

- 在第一层收敛后的文本上运行，**从左到右扫一遍**，只维护一个「剩余额度」。收敛后再对**原文**运行一遍，把仍然露出的命中补上：第一层抹掉一个值时，可能连带抹掉其中的密钥词，后面或下一行的随机串就失去了提示。
- 触发：每一处密钥词（含 `Authorization`、`Cookie`、`Bearer`；重叠、相邻、位于片段内部的都算）结束时，剩余额度重置为 200。密钥词之后紧接着的标识符部分若不含数字，且以上述排除后缀结尾（如 `token_count`、`密码_count`），则不触发；占位符里的字样不触发。标识符指连续的 ASCII 字母、数字、`_`、`-`，以及紧贴其中或其后的占位符（占位符视作含数字）；中文密钥词后面同样算。
- 额度：每经过一个普通字符减 1；占位符与被抹除的片段不减，**但被抹除片段内的密钥词照常把额度重置为 200**。因此替换前后额度相同，一遍即收敛。片段开始时额度大于 0 就完整判断该片段。到行尾清零；但最后一个密钥词所在的标识符之后本行再无文字时，带着 200 额度进入下一个非空行。被抹除的部分若从标识符内部或紧贴其后开始，视为标识符的一部分，不算「其后的文字」（`token-随机串` 换行后仍传递）；与标识符隔开的占位符或被抹除片段算文字（`token: 随机串` 不传递）。
- 切片：按空白、引号、**一切非 ASCII 字符**、`, ; : = ( ) [ ] { } < > | / \ & ? *` 切开，末尾的 `=` 归前一片。
- 片段内含密钥词时，除了整个片段，还要判断「从每个密钥词结束处到片段末尾」，这样 `token-值`、`secret值`、`token-值-token` 都能覆盖，且多一个密钥名不会让原本命中的变成漏判。
- 本节规则在测试中另有一份按字面直译、不求速度的参考实现，与正式实现随机对照，区间必须完全一致。
- 抹除「像随机串」的片段：达标，同时含字母与数字，并且满足其一：字母与数字相邻切换不少于 3 次；大写、小写、数字三类相邻切换的次数不少于长度的一半。片段整体不满足，但其中任意一段连续的字母数字满足时，同样抹除（否则 `值@h` 会被紧贴的符号稀释）。标准 UUID（8-4-4-4-12）除外。

**保留原文**（第一层中除厂商令牌、JWT、PEM、`Authorization` 方案凭据外都适用；值是否加引号、是否在函数参数里，规则相同）：`${标识符}`、`$(…)`、全大写环境变量 `$NAME`、`<placeholder>`、全 `x` 或 `*`、整个值恰好是本脱敏器的占位符；不含数字的点号标识符路径；函数调用（读到配对的右括号，参数可为字符串或多个，但参数中没有达标且含数字的内容）；以 `/`、`./`、`../`、`~/` 开头且没有任何一段达标又含数字的路径。

**已知限制**（写入威胁模型）：短于 12 字符的口令；不像随机串的口令（如 `correcthorsebattery`、`Summer2024Pass`），只有直接写成第一层列出的形式才抹除，标点叠加的写法可能漏；像随机串但与键名相隔超过 200 字符或两行以上；没有任何密钥名提示的裸口令。厂商令牌、JWT、PEM、URL 凭据不受此限制。代价：密钥名同一行里的提交哈希等随机串会被一并抹除。

**范围冻结**：第一层的写法清单到此为止。之后发现的问题，只有以下几类阻塞里程碑：第二层定义范围内的漏判；第一层单一写法（不叠加）的漏判；挂死、耗时失控、不幂等、偏移错误，或普通输入因无法收敛被整段拒绝。**多抹不阻塞**，只要误抹基线不超过 0.05%。其余记入 M6 评测清单，用真实数据的命中率决定是否处理。

### 3.6 词法与检索

- 分词位于 `core::lexical`（`INDEX_TOKENIZER_VERSION`）。CJK 范围需含扩展 A、B 以上、兼容表意文字、平假名、片假名、谚文；`budget::is_cjk` 复用同一判断。
  - `bi`：每段连续 CJK 的相邻二元组；`uni`：每个 CJK 单字；`ident`：非 CJK 词的小写原串（`.env`、`__init__`、`/src/main.rs` 等有意义的首尾符号必须保留），加 `camelCase`、`snake_case`、`kebab-case`、路径、`::`、`.` 的切分结果；版本号指左右都不接字母数字（左侧可有 `v`；中日韩文字算边界，`3.51.3版` 中的 `3.51.3` 是版本号）的「数字.数字…」最长片段，如 `3.51.3`；无论独立出现还是在路径、包名、文件名（`kit-3.51.3.zip`）中，都出一个完整词项，不得拆成数字碎片。`-beta` 之类的后缀按普通词切分，不要求与版本号连成一项。整个切分必须线性。片假名间隔号 `・` 不算文字。
- 查询：所有词项用双引号包裹并转义，**用户输入永远不能成为 FTS5 语法**。CJK 段长度 ≥ 2 用 `bi`，长度 1 用 `uni`；词项间 `OR`。
- 分块：L1 事件按约 1200 字符分块，重叠 120，优先断在换行或句界；L2 一个版本一个文档，标题与正文同列。
- `docs` 收录：L2 的 `effective` 版本，以及不为 `dismissed` 的 `head` 版本；L1 所有事件（正文为空则收录动作摘要）。归档、被取代的记忆不收录。
- 候选 → 回查：每条查询在记忆与事件两层**分别**取候选（否则几条记忆会被大量对话挤出前 200 名）。每层取 FTS 前 200 名，在 `store.db` 的同一个读事务内重新读取，过滤项目、scope、时间、归档、过期、作者，再按 `event_id` 或 `memory_id` 聚合。回查后仍有效的不足 200 条时继续取，直到够 200 条、取完或该层已取 1000 条。
  - **候选池只由请求内容与两个库的内容决定，与 `limit`、`cursor` 无关**：每一页都在同一个池、同一套分数上截取，因此不重不漏；池中条目给完即没有下一页。
  - 记忆的 `docs.docid` 用负数、事件用正数，这样 FTS5 能按 `rowid` 范围只扫描其中一层。
  - 常见词：文档数 ≥ max(2000, 总数的 20%) 的词项只参与打分，不单独带出候选；全部词项都常见，或这样得到的有效候选不足 50 条时，改用全部词项重取该层。
- 打分：`覆盖率`（查询词项在回查文本中的 IDF 加权命中比例）与 BM25 归一值按 0.6 / 0.4 混合，再乘信任档位：`human_approved` 1.0、`human_verbatim` 0.95、`policy_override` 0.85、`proposed` 0.7；L1 真人 0.8、其他 0.65。并列时按时间降序、ID 升序。
- `match_quality`：最高覆盖率 ≥ 0.6 为 `strong`，≥ 0.3 为 `weak`，其余为 `none` 且返回空结果。阈值是具名常量，M6 用评测校准。
- 无查询词时按时间倒序枚举，`match_quality` 省略。事件的过滤条件（项目、时间、排除的会话、游标位置）全部写进 SQL，借助 `events` 上 `(COALESCE(occurred_at, recorded_at) DESC, id)` 的索引按序读取，够一页即停。
- 游标不透明，编码查询哈希与位置；查询变了则拒绝。
- **接口**：`recall(truth: &TruthStore, index: &IndexStore, req: &RecallRequest, now_ms) -> Result<RecallOutcome, StoreError>`，两个库都可以是只读连接。
  - `RecallRequest`：`queries`（0–8 条，每条 ≤ 512 字符，超出属于 `InvalidRequest`）、`layer`（`Refined`、`Transcripts`、`All`）、`projects`（`GlobalOnly`、`Only(ProjectId)`、`All`）、`after`、`before`、`as_of`、`include_human_only_states`（默认否，供人类 CLI 看已归档、已否决的条目；只影响记忆：改为逐条扫描真相库，不走索引，BM25 归一值以覆盖率代替；事件仍走索引，不得把全部事件读入内存）、`exclude_session`（厂商与会话 ID，排除当前会话自己的原文）、`limit`（1–50）、`cursor`。
  - `Only(p)`：全局记忆 + 项目 `p`（沿 `merged_into` 归一后同组）的记忆 + 至少有一个会话属于该组的事件。`GlobalOnly`：只有全局记忆，没有事件。尚未归类的会话只在 `All` 中出现。
  - `after`、`before` 比较事件的 `occurred_at`（为空时用 `recorded_at`）与记忆版本的 `recorded_at`，前闭后开。`as_of`：只保留该时刻已记录、且 `valid_from ≤ as_of < valid_to` 的版本；未给出时以 `now_ms` 判断有效期与 `expires_at`。
  - 结果：命中列表、`match_quality`、`next_cursor`、`index_lag`（`max(change_log.seq) − applied_seq`）。记忆命中带记忆 ID、命中的版本 ID、标题、类别、`stance`、`lifecycle`、信任档位、是否 `pinned`、取代关系；事件命中带事件 ID、所属会话、角色、作者、时间。两者都带一段来自**真相库**的摘录（≤ 400 字符，围绕命中词）及其字符区间。索引库中的文字永远不直接返回。
  - 同一条记忆的 `head` 与 `effective` 都命中时合并为一条，取得分高的版本，档位按该版本自己的状态。
- 覆盖率的 IDF 用 `fts5vocab`（连接内的临时虚表）取词项的文档数，`idf = ln(1 + (N − df + 0.5)/(df + 0.5))`；多条查询各自计算，取最高。记忆按「标题 + 正文」整体算，事件按命中的分块算。BM25 归一值 = 该候选的 BM25 ÷ 同一条查询在两层候选中的最高值。
- 查询在 FTS 层先按 `docs` 的列粗筛（项目、层、时间），粗筛不得漏：事件的会话跨多个项目或未归类时 `docs.project_id` 存空，粗筛条件放行空值，再由回查精确判断。
- 硬删除预览的提示：`count_events_sharing_text(truth, index, target) -> Result<Option<usize>>`，返回仍含有被删事件正文（归一化后完整包含，且达到 §3.10 的门槛）的其他事件数；待删事件超过 200 条或索引未追平时返回 `None`（表示未统计），不得当作 0。

### 3.7 `index.db` 一致性

- **现有缺陷**：`IndexStore::init` 在 `store_id`、`store_epoch` 或版本不匹配时直接覆盖元信息并保留 `applied_seq`，旧索引会冒充最新。改为：任一不匹配、`quick_check` 失败或打开报错 → 关闭连接，删除 `index.db`、`-wal`、`-shm`，重建为空库，`applied_seq=0`。
- `applied_seq > max(change_log.seq)` 同样视为不匹配。
- 追赶：按 `seq` 分批（≤ 500）读取，同一实体只处理最后一次；动作统一为「删掉该实体全部文档，再按真相库当前状态插入」；`applied_seq` 与文档在同一事务推进。
- 全量重建：在一个 `store.db` 读快照内取 `max(seq)` 并遍历所有实体，写入同一套渲染函数。
- 等价性由测试保证：对随机操作序列，增量结果与重建结果逐行相等（忽略 `docid`）。
- **接口**：
  - `IndexStore::open(path, store_id, store_epoch) -> Result<(Self, IndexOpenOutcome)>`，`IndexOpenOutcome ∈ {Ready, Recreated { reason }}`；`index.db` 与备份一样先以 0600 创建。`IndexStore::open_read_only(path, store_id, store_epoch)` 遇到不匹配返回 `Err(IndexMismatch)`，绝不删除文件。删除前确认路径是普通文件；符号链接直接报错。
  - `catch_up(&mut self, truth: &TruthStore) -> Result<CatchUpReport>`：一直追到调用开始时的 `max(seq)`。每批在一个 `store.db` 读快照内读取，写入 `index.db` 的一个事务；两批之间不持锁。`rebuild(&mut self, truth)`：在同一个库文件里清空后重建，单个事务或分批均可，但中途失败后再次打开必须能识别为未完成并重来（`applied_seq` 最后才写）。
  - `checkpoint_truncate(&self) -> Result<bool>`、`applied_seq()`。
- 渲染（一个实体 → 若干文档）只有一个函数，增量与重建都调用它。L2 收录规则见 §3.6；`docs.version_id` 对事件为空串。`change_log` 中的实体在真相库里已不存在时，等同删除。
- 归档、取代、会话归类等只改状态的变更同样有 `change_log`，因此收录与否只看当前状态。
- 性能（release，手动基准）：10 万条事件（平均 500 字符）全量重建 ≤ 60 s；1000 条变更的追赶 ≤ 2 s；10 万条事件上单次 `recall` 的 P95 ≤ 100 ms，无查询词枚举（含只有少量事件的项目）≤ 300 ms。

### 3.8 L1 入库

- **类型位置**：`NormalizedEvent`、`ToolAction`、`IngestIssue`、`SourceCursor` 移到 `core::ingest`，`siltbed-adapters` 重新导出。store 与 adapters 互不依赖。`IngestIssue` 增加必填的 `native_session_id`：说不出属于哪个会话的 issue，会话被删时就找不到它。
- **入口**：`TruthStore::ingest_batch(&IngestBatch, now_ms)`。一批只属于一个来源 `(provider, locator)`，含 `expected_cursor`（`None` 表示来源应不存在）、`next_cursor`、`fingerprint`、`parser_version`、会话信息、事件、issue。一批不超过 200 个事件，超出、`provider` 前后不一致或会话未声明属于调用方错误，返回 `InvalidBatch` 且零写入。
- `ingest_batch` 在一个事务内：校验游标前值（不符返回 `CursorConflict` 与当前游标，零写入）→ 会话 upsert → 逐条过墓碑 → 事件 upsert → 关联 → issue → 推进游标 → `change_log`。返回各类计数、`commit_seq`，以及新增或变化的事件 ID（供证据核验）。
- **游标不放日志内容**：`SourceCursor` 只有两个整数，`byte_offset`（行首在解压后内容中的位置）与 `item`（该行已入库的条目数），没有可以携带文字的字段。凑不齐的动作不得暂存，做法见 §3.12。
- **来源字段**：`locator` 被脱敏命中时，改存 `sha256:<十六进制>`；本来就以 `sha256:` 开头的也同样换算（查找时规则相同，不会互相冲突，也不丢日志）；`fingerprint` 只接受 16–128 位小写十六进制，否则 `InvalidBatch`。`sources.last_error` 只存 `[a-z0-9_]{1,64}` 的错误码。
- **脱敏在 store 内执行**，不信任调用方：正文、动作的 `kind`、`tool`、`target`、会话标题、`cwd`。`quoted_spans` 按偏移映射换算。`cwd` 被脱敏命中时存空。
- **`vendor_meta`**（事件与会话）只接受单层对象：键为 `[A-Za-z0-9_.]{1,64}`，值为数字、布尔、空值或不超过 200 字符的字符串。不符合、或「键」「值」「键: 值」「键: "值"」任一形式被脱敏命中的条目（数字按其文字形式同样检查），单独丢弃该条，不影响事件。`author_basis` 须为 `[a-z0-9_]{1,64}`，否则按标识不合法处理。
- **单条失败不拖垮整批**：脱敏失败、标识不合法（厂商、会话 ID 同 §3.3；`dedupe_key` 与 `native_event_id` 为 1–256 个可见 ASCII 字符且不被脱敏命中；会话 ID 被命中同样算不合法）或区间越界时，跳过该事件，记一条不含原文的 issue（`redaction_failed`、`invalid_identity`、`invalid_span`），其余照常，游标照常推进。标识不合法或有墓碑的会话，连同它指定的项目一起忽略，指定了不存在的项目也不使整批失败；其他会话指定不存在的项目仍是调用方错误。
- **ID 稳定**：`event.id` 由 `(provider, dedupe_key)`、`session.id` 由 `(provider, native_session_id)` 确定性导出（带域分隔的 SHA-256 截断为 UUIDv8），保证重建后不变。
- **事件内容哈希**覆盖角色、脱敏后正文、动作。已存在的事件：
  - `parser_version`、`author_rule_version`、`redactor_version` 任一更高且没有更低的 → 更新整行。例外：内容哈希、`quoted_spans`、`author_rule_version` 都没变，新作者是 `unknown` 而库中已知时，保留库中的作者、来源、依据与 `vendor_meta`（这次没读到 T3，不等于作者变了）。
  - 任一更低 → 保留原值；内容哈希相同才补关联。内容哈希不同时不新增也不更新关联，该会话此前没有关联过这条事件则记 `dedupe_content_conflict`。
  - 版本相同、内容哈希相同：作者信息也相同，或新作者是 `unknown` → 只补关联；库中作者为 `unknown` 而新值不是 → 更新作者、来源、依据、`quoted_spans` 与 `vendor_meta`（T3 信息晚到的正常情形）；其他作者差异保留原值并记 `author_conflict`。
  - 版本相同、内容哈希不同 → 保留原值并记 `dedupe_content_conflict`，不覆盖、不合并，**也不新增或更新关联**：否则别的会话会凭空拥有这条事件，造成跨项目升格与误删。
- `redactor_version` 升级不主动重写旧数据，由 `doctor` 提示；只有来源被重新扫描时才顺带更新。
- **关联**：一条事件可属于多个会话。同一批内对同一「会话 + 事件」的多次声明先合并（取最后一次）再与库中比较。关联已存在时以新值更新 `ordinal`、`inherited`、`source_id`。关联新增或变化也写该事件的 `change_log`，因为它影响归属项目。
- **会话 upsert**：非空新值覆盖旧值，空值不覆盖；`started_at` 取最小，`last_event_at` 取最大；父会话不存在时先建空会话行（父会话有墓碑则不建、不关联），禁止自指与成环（只有真实成环才忽略父关系，不设层数上限）。同一批声明的父关系一起判定：只看彼此与批外会话的关系，不看它们要替换的旧关系；成环时先声明的有效，落选的会话若仍能保留旧父会话则保留。这样重放同一批得到同样的结果，且零写入。
- **墓碑**：会话有墓碑 → 整个会话的行、事件、issue 全部跳过，只计数；事件有墓碑 → 跳过该事件（只要 `dedupe_key` 合法就先查墓碑，早于其他任何校验），并把它所在会话的 `title` 与 `vendor_meta` 清空、记下 `sessions.text_purged_at`，此后不再接受该会话的这两个字段与适配器传来的 issue（标题往往就是第一句话，issue 的字段名也可能重复原文）。键为 `HMAC(密钥, 域 ‖ provider ‖ 原生键)`，用规范编码。
- **issue**：只记结构，**不存任何正文片段**（去掉 `redacted_snippet`）。`reason` 为 `[a-z0-9_]{1,64}`；`line_type` 为 `[A-Za-z0-9_.:/-]{1,64}`；`shape` 不超过 200 字符，只含 `[A-Za-z0-9_.:,{}\[\]|?-]`；后两者不符或被脱敏命中时存空。`(source_id, position, reason)` 唯一，重复扫描时覆盖。`position` 是 1–256 个可见 ASCII 字符的来源坐标，不符时存 `invalid`；store 自己记的 issue 用 `event:<会话>#<ordinal>`、`session:<会话>:<字段>`，会话标识不合法时会话部分写 `?`。定位不得依赖批次或游标，保证同一批重放零变化。适配器传来的 issue 若会话标识不合法，只存 `position=invalid`、`reason=invalid_identity` 与长度。保留 30 天，每次入库顺带清理至多 100 条过期项。
- **项目归属**：
  - `ensure_project(&ProjectIdentity, now_ms)`：依次按 `git_remote`、`git_common_dir`、`t3_workspace`、`cwd` 查别名，命中即返回并补齐缺少的别名；都未命中则新建，有 Git 信息为 `repo`，否则为 `dir`。不同别名指向不同项目时，以优先级最高的为准，其余别名不改动并在返回值中列出，**绝不自动合并**。返回的项目一律沿 `merged_into` 找到最终项目（限深 16，成环报损坏）。
  - 别名归一：`git_remote` 去除凭据、协议差异（`git@host:a/b.git` 与 `https://host/a/b` 相同）、末尾 `.git` 与 `/`，主机名小写；路径须为绝对路径、不超过 4096 字节，去掉末尾 `/`，不解析符号链接；`git_common_dir` 中的 `.` 与 `..` 按字面消去，相对路径以同一请求的 `cwd` 为基准拼成绝对路径，没有绝对 `cwd` 时忽略；相对的或含 `.`、`..` 段的 `cwd`、`t3_workspace` 忽略（否则 `/a/../b` 会被归到 `/a`）。远程地址按结构解析后去掉用户信息，IPv6 主机写成统一形式，无法明确解析的不建别名。检查「归一前」的形式时保留主机名原来的大小写。归一**前后**任一形式被脱敏命中的别名不入库。
  - 会话的 `project_id` 允许为空，表示尚未归类，外发策略按 `unsorted` 处理。`cwd` 与 `t3_workspace` 别名按**路径分段**做最长前缀匹配，逐段向上查找，不得一次生成全部前缀。
  - 新增别名后回填：把 `cwd` 能匹配且尚未归类的会话归入项目，为其全部事件写 `change_log`，并返回受影响事件供证据核验。已归类的会话不自动改归。

### 3.9 证据核验

- 候选事件：`role=user`，`author_kind=human`，`occurred_at` 在 `[版本 recorded_at − 24 h, + 2 min]`。已知会话 ID 时限定同一会话；未知时限定同一厂商与同一项目。
- 存储层**不接受「证据已失效」这类断言**，只接受「请重新检查」和「这里有一个候选」。两个入口都先在写事务内自己判断当前绑定，因此迟到或重复的通知不会造成错误改动：
  - **仍有效**（指纹一致且来源约束成立）→ 任何输入都是空操作，包括 `ambiguous` 与 `unmatched`。用户后来又说了一遍同样的话，不影响已有绑定。
  - **指纹变了但原句仍成立**（重新检查原事件，来源约束成立且引用仍在原文中；已凭 `human_verbatim` 生效的版本还须满足 §3.1 的文本条件）→ 刷新指纹与区间，保持生效与锁定；若该版本仍待审，刷新后照常过一次门控。
  - **已失效** → 候选合格则改绑；否则证据标为 `stale`、`ambiguous` 或 `unmatched`，`human_verbatim` 撤销，`human_approved` 保持生效并进入待审复核。
  - **从未绑定** → 候选合格则绑定；候选来源不符时拒绝且零写入；单纯的「请重新检查」是空操作。
- 状态没有变化时不写库、不产生 `change_log`。
- `event_id` 表示最近一次绑定的事件，转为 `stale`、`ambiguous`、`unmatched` 时**保留**，供硬删除查找，只有 `purged` 才清空。是否有效只看 `source_state`。
- 已生效版本的重核只判断证据是否仍成立，不重新评估取代、锁定、现有 `effective` 等「能否首次升格」的条件。
- 会话已知但尚未归入项目时，项目级记忆视为来源未定，不得升格，等归类后重试；`global` 记忆的证据会话所属项目须与版本的 `origin_project_id` 一致。
- 渲染时同样核对会话、项目与时间窗，防止会话改归其他项目后仍注入。
- 已失效且未改绑时再次检查为空操作，不得重新唤起已完成的复核。
- 归一化后包含该引用的不同事件：0 个 → 保持 `pending`；1 个 → `matched`；多个 → `ambiguous`。写入时立即试一次；之后每个采集批次提交后重试；满 24 h 仍未命中 → `unmatched`（时间相加溢出视为未满；由 M2 的候选生成方保证时间，存储层不再校验）。
- `matched` 之后再过 §3.1 门控，两件事分开记录：来源属实不等于可以自动注入。定位引用不得依赖门控是否放行：`handoff` 的证据与其他记忆一样绑定、刷新、改绑、失效，只是永远不会因此升格，也仍然只渲染元信息。
- **自动核验**（M2a）：`TruthStore::verify_evidence(scope, after, now_ms, limit)`，由 store 自己枚举、找候选、调用上述两个入口，每条证据一个事务。返回处理数量、各结果计数与续页位置 `next`（`None` 表示处理完）。一轮内按 `(version_id, ord)` 排序，下一页从 `next` 继续；结果没有变化的证据不会离开待处理集合，从头再来只会反复取到同一页。`scope` 三种：
  - `Version(id)`：写入记忆后立即试一次。
  - `Events(ids)`：入库或归类之后。包括绑定在这些事件上的证据（重新检查），以及厂商、会话或项目、时间窗与这些事件相符，状态为 `pending`、`unmatched`、`stale` 的证据（重新找候选）。因此迟到的日志仍能让 `unmatched` 变为 `matched`。
    调用方每次入库后按不超过 200 个事件一组调用。
  - `Sweep`：定时调用。处理全部 `pending`，满 24 小时仍无候选的标为 `unmatched`。
- `ambiguous` 不自动重试，除非绑定的事件变化；删除事件后仅剩一个候选的情况也不自动改绑。
- 已被人工批准但证据仍为 `pending` 的版本同样参与核验；已归档、被取代、`dismissed` 的 `head` 不参与找候选，但已有绑定照常重新检查。
- 候选按时间窗走索引，再逐条做归一化包含判断；查到第二个不同事件即可停止。
- 事件更新后重算 `evidence_stamp`，变化则重新核验；不再成立时按 §3.3 处理。

### 3.10 硬删除

- 目标：记忆、事件、会话、项目。全部在一个 `store.db` 事务内，先写墓碑再删行。
- **预览与执行共用同一个规划函数**：`plan_purge(target)` 只读，返回将删除的会话、事件、记忆数量，以及将保留但需要人留意的记忆；`purge(target, now_ms)` 在写事务内重新规划再执行，返回实际结果。目标不存在时返回 `NotFound` 且零写入。
- 会话：写会话墓碑与其全部事件的墓碑，删除事件本体（包括与分叉会话共享的事件）。子会话保留，`parent_session_id` 置空。删除 `ingest_issues` 中属于该会话的记录。
- 事件：写墓碑后删除；曾关联它的会话保留，但按 §3.8 的墓碑规则清空 `title` 与 `vendor_meta`、记 `text_purged_at`，并删除它们的 `ingest_issues`。
- **原文与记忆**（用户 2026-12-23 决定：亲自批准过的保留并列出，其余清掉）。事件被删时，下列记忆算「相关」：
  - 任一版本的证据绑定被删事件（含已失效的绑定）；
  - 或者来源相符——版本的厂商与会话等于事件所在会话，或记忆的 `project_id`、版本的 `origin_project_id` 与事件所在会话的项目相同（沿 `merged_into` 比较；会话未归类时只看会话）——并且记忆的任一文本字段是被删事件正文的**副本**：归一化后（区分大小写）两者相同且不短于 8 个字符；或一方只是另一方的一部分，被包含的一方按「ASCII 字符计 1、其他字符计 2」不低于 16。文本字段指各版本的标题、正文、`reason`、`refs`、`quote` 与审计理由（`actor=daemon` 的除外，它们都是固定代码；人写的理由即使与某个代码相同也算）；`refs` 多是文件名、网址等名称，事件里只是提到它不算副本，只有整段事件正文出现在 `refs` 里才算。来源不符的记忆不动。
  - 门槛分两档的原因：一句「continue」或标题「database」会出现在同一项目的大量记忆里，8 个英文字母只是一个单词，按包含处理会误删无关记忆。
- 相关记忆的处理：
  - 有证据经**实时核对**（§3.9 的当前绑定判定，不是只看库中的 `source_state`）仍有效绑定在其他存活事件上，且没有证据绑定被删事件 → 保留并列出（`EvidenceBoundElsewhere`）。
  - 经人确认过（有过人类 `approve`，或任一版本由人直接写入）→ 保留并列出（`HumanConfirmedCopy`）。其余字段可能仍含原文，由人决定是否另行删除该记忆。
  - 以上两种保留都要清理证据：绑定被删事件的，或 `quote` 与被删原文相符且未有效绑定在别处的，置为 `purged` 并清空 `quote`。若当前生效版本靠 `human_verbatim` 生效而它的证据被清除，按证据失效处理：撤销生效、解除锁定并记审计。
  - 其他（`human_verbatim`、`policy_override`、`proposed`、`dismissed`、已归档）→ 整条硬删，含全部版本与墓碑；被 `pin` 的也删，预览中标明。
- 预览逐条列出将删除的记忆（ID、原因、是否 `pinned`）与保留的记忆（ID、原因），不含正文。
- 不处理的情形写入威胁模型：其他事件中独立出现的相同文字（如助手复述）；只摘取原文一部分并混入其他文字、又没有 `quote` 的记忆；低于上述门槛的短片段；事件正文后来被解析器或脱敏器升级改写，而记忆引用的是旧正文、又从未绑定过该事件。
- 项目：先沿 `merged_into` 找到最终项目，连同所有并入它的项目一起处理。删除其全部会话（按上面的会话规则）与 `scope=project` 的记忆；清空名称与别名，`no_egress` 置 1、`allow_l1_sync` 置 0，保留 `projects` 空壳行，因为全局记忆的版本不可变且引用其 `origin_project_id`。来源为该项目的全局记忆保留并列出，但未经人确认、又含有被删原文的，仍按「原文与记忆」整条删除。
- 被删记忆若取代过其他条目：先把那些条目置为已归档并清空 `superseded_by`（审计 `actor=daemon`，原因 `superseder_purged`），再删除，避免它们自动复活或撞上 `topic_key`。取代者与被取代者同在删除范围内时，任何中间状态都不得让被取代者变回活跃（会与重新启用的 `topic_key` 冲突）。
- 记忆：墓碑键为 `HMAC(memory_id)` 与每个版本的 `HMAC(dedupe_hash)`；`remember` 在自己的写事务内检查，命中后者时返回新增的 `RejectedPurged`，零写入。更新已有记忆时只查该记忆的 ID，不查内容：另一条记忆改成曾被删除的措辞是新的决定。检查位置在幂等键之后、定位目标之前。人类写入同样受限。
- 墓碑按稳定身份（会话 ID、`dedupe_key`、记忆 ID、`dedupe_hash`）拦截重扫与重放，不按内容拦截：人重新说一遍或重新写入不同的请求不受影响。因此适配器的 `dedupe_key` 规则一经使用不得更改。
- 规划的耗时不得是「事件数 × 记忆字段数」的逐对比较（可用多模式匹配），也不得把全部待删正文同时留在内存；候选记忆的文本字段会一次读入内存（单机、单用户，规模按万条计）；同一段文字先收集所有出现它的事件来源，最后再看归属，避免大量事件与大量记忆共用一句话时逐对相乘；比所有记忆字段都长的事件不可能被某个字段包含，不参与反向匹配。
- 每个被删的事件与记忆写一条 `change_log`（`delete`）；保留但证据变化的记忆写 `upsert`。
- 两个库的所有连接都设 `temp_store = MEMORY`：SQLite 默认把语句日志与排序数据写到系统临时目录，其中有原文，硬删除清不到。删除 10 万条事件的项目时，执行期间把页缓存临时放大到 256 MiB，持锁约 5 秒以内（期间其他写入等待）。
- 提交后立即对 `store.db` 执行 `wal_checkpoint(TRUNCATE)`。被其他读连接挡住或出错时，内容已经删除，但旧页可能还在 WAL 中：返回 `wal_truncated=false`，不得报错掩盖「已删除」，也不得当作已清干净。
- 收尾（M2b）：同步追赶索引 → 对两个库执行 `wal_checkpoint(TRUNCATE)` → 生成新备份 → 销毁旧备份。任何一步失败都要如实返回哪一步未完成，不得报告成功。
- 验收：对数据目录全部文件做字节搜索，被删原文不得出现（覆盖 UTF-8 原文、bigram 与 FTS 段），列在「保留」中的记忆除外。M2a 先对 `store.db` 与其 WAL 验收，M2b 覆盖全部文件。

### 3.11 打开、备份与损坏

- **不悄悄新建空库**：`TruthStore::open_or_init(paths: &SiltbedPaths) -> Result<TruthStore, StoreError>` 供 daemon 使用（现有 `open` 只给测试与已知存在的库用）。
  - `store.db` 存在且非空 → 打开；报 `SQLITE_CORRUPT`、`SQLITE_NOTADB` 或版本过高都原样返回错误（`StoreCorrupt`、`UnsupportedSchemaVersion`），不改动任何文件。
  - `store.db` 不存在或长度为 0，且没有任何使用过的痕迹（`store.db-wal` 非空、`index.db`、备份目录中有备份文件、`quarantine/` 非空，任一都算痕迹）→ 新建。
  - `store.db` 是完好但从未提交过任何内容的空库（`user_version=0` 且没有任何表），且除 WAL 外没有其他痕迹 → 上次创建到一半中断，继续创建。
  - 否则 → `Err(StoreMissing)`，零写入。空库会让用户以为记忆全部丢失，也会让墓碑失效。
- **损坏隔离**：`TruthStore::quarantine(paths, now_ms) -> Result<PathBuf>`，由人类命令调用：把 `store.db`、`-wal`、`-shm` 移到 `<root>/quarantine/store-<now_ms>/`，目录 0700；之后因痕迹存在，仍不会自动新建空库，只能恢复备份或显式初始化（`TruthStore::init_new(paths)`，存在 `store.db` 时拒绝）。
- **备份**：`<root>/backups/store-<now_ms 13 位>.db`，目录 0700，文件 0600。
  - `create_backup(truth, paths, now_ms) -> Result<BackupOutcome>`：先对真相库 `quick_check`，不通过则返回 `SourceCorrupt`，不生成也不删除任何备份；用 `VACUUM INTO` 写到同目录临时文件（不含已删除的空闲页）→ `fsync` → 只读打开并核对 `quick_check`、`user_version`、`store_id` → 改名 → `fsync` 目录。失败时删除临时文件。启动时清理遗留的临时文件（包括恢复中断后留在 `<root>` 下的 `.store-restore-*.db.tmp`，它可能是一份完整的库）。
  - `rotate_backups(paths, keep = 7)`：只删除名字完全符合上述格式的普通文件，按时间保留最新 7 份；不跟随符号链接。
  - `list_backups(paths)`。
- **恢复**：`restore_backup(paths, backup, now_ms) -> Result<RestoreReport>`，只允许在没有 daemon 持锁时由人类命令调用（锁由调用方检查）。先验证备份（旁边还有非空 `-wal` 的拒绝，否则会悄悄丢掉其中的内容），复制为临时文件并**换新 `store_epoch`**（取旧值与备份值的较大者加 1）→ `fsync` → 删除 `index.db` 三个文件 → 把现有 `store.db` 三个文件移入 `quarantine/` → 改名。先删索引，是因为旧库读不出 `epoch` 时，新 `epoch` 可能与旧索引相同。中途失败必须留下完整的旧库或完整的新库之一，并可从 `quarantine/` 手工找回。
- **硬删除收尾**：`finish_purge(truth: &mut TruthStore, index: &mut IndexStore, paths, now_ms) -> Result<PurgeCleanupReport>`。
  - 硬删除事务内写 `meta.purge_cleanup_pending = now_ms`；收尾全部完成才删除它。daemon 启动时、每日任务时发现它存在就重试。
  - 步骤：索引追到最新 → 两个库 `wal_checkpoint(TRUNCATE)` → 生成新备份 → 删除其余全部备份（含遗留临时文件）。这份新备份里不带 `purge_cleanup_pending`：否则日后恢复它，会再次触发收尾并删掉其他所有备份。前一步失败时，后面仍可安全执行的步骤照常执行；但新备份没有生成成功时不得删除旧备份。
  - 报告逐步列出完成与否和原因，`complete` 只有全部成功才为真。旧备份删不掉时列出文件名。`quarantine/` 里的旧库可能含被删原文：不自动删除，在报告中列出，由人决定。
- **启动**：`TruthStore::startup_maintenance(paths, now_ms)`：WAL 截断一次、清理备份临时文件，返回是否有未完成的硬删除收尾。

### 3.12 日志解析（M3）

格式以 `VENDOR_FORMATS.md` 为准，这里只写跨厂商的规则。

- **结果只取决于文件内容**，与何时读取、分几批读取无关。共用底层在 `adapters::reader`：逐行读取、分批、动作成组、游标、续读都由它负责；各厂商只实现 `LineParser`，把一行变成若干条目（文本、动作、动作结果、一轮结束）。厂商代码不得自己保存跨行状态来影响输出。JSON 字段的读取与类型核对（`json`）、目录扫描（`scan`）、标签块识别（`text::tag_blocks`）也各只有一份，三家共用。
- **分批**：每批最多 200 个事件、200 条 issue 或 32 MiB 原始内容。批次可以断在一行的中间，由游标的 `item` 记录。用任意大小的批次、每批重新打开文件，都必须能读到末尾。
- **动作成组**：连续的动作并入其后第一条助手文本。遇到用户消息（哪怕正文为空）、一轮结束、满 100 个动作、跨度超过 8 MiB、超长行时，单独成为一条正文为空的助手事件，`dedupe_key` 为 `<组内第一个动作的键>:actions`（同一行可能还有文本，不能共用键），顺序号与时间也取第一个动作。组未闭合时游标停在组的开头。晚于成组才到的结果忽略。
- **尾部未定稿的行**（Antigravity `RUNNING`）：后面还没有完整的行时，停在它之前；已有则按定稿处理。
- **指纹**：首行的 SHA-256。指纹变了、游标超出文件，或游标前一字节不是换行，都从头重读，靠 `dedupe_key` 去重。
- **会话信息**（`cwd`、版本、父会话等）只从文件开头 100 行内取，每次打开都重新取，不随读取位置变化。
- **注入块**：`<siltbed_memory>` 在正文与动作的 `target` 中剥除后才计算 `quoted_spans`。单条正文超过 1 MiB 时截断并标 `text_truncated=true`。
- **issue**：未知类型每次读取每种只记一条，位置 `type:<类型>`；坏行位置 `offset:<行首偏移>`，原因取 `invalid_json`、`invalid_utf8`、`line_too_long`、`zstd_truncated`、`transcript_too_large` 等。只含键名、类型与长度。坏行由共用底层统一记录，厂商代码只返回原因。
- **键**：所有 `dedupe_key` 用同一套字符与长度检查，最长 248 字节（给 `:actions` 留出位置）；不合规的条目不入库，记 `invalid_key`。
- **来源定位 `locator`**：Claude 与 Antigravity 用文件路径；Codex 用 `rollout:<uuid>`，因为文件会移动并压缩。同一 `uuid` 有多个文件时，`sessions/` 优先于 `archived_sessions/`，`.jsonl` 优先于 `.jsonl.zst`。
- **发现**：结果按 `locator` 排序、无重复；不跟随符号链接，遇到时忽略且不计数；名字不合规或读不了的只计数，不报错。目录不存在等于没有来源。
- **版本**：`dedupe_key` 与 `ordinal` 的规则永远不变；其他输出有变化时升 `parser_version`；作者规则（含 §4 的 T3 判定）有变化时升 `author_rule_version`。
- **动作摘要**：`kind` ∈ `command`、`file_change`、`file_read`、`search`、`web`、`delegate`、`mcp`、`tool`；`target` 最多 512 字符，只取命令、路径、查询词这类单个字段，不得放整个参数对象或工具输出。

**T3 增强**（`VENDOR_FORMATS.md` §4）分三处：

- `core::t3`：`T3Session`、`T3Message` 纯数据类型。
- `store::t3`：只读行读取器 `T3Reader`。`open(path) -> Result<Self, T3Unavailable>`，`T3Unavailable ∈ {NotInstalled, SchemaMismatch, Busy, Failed}`；`sessions()` 取全部映射；`messages(session, from_ms, to_ms, ids)` 取这些线程在时间窗内的用户消息，以及 `ids` 点名的消息。只读打开，`busy_timeout` 50 ms，每次查询取完即结束，不持有读事务。Schema 与规范不符返回 `SchemaMismatch`，不猜测。
- `adapters::t3`：`attribute(events, messages, claimed)`，纯函数。只处理 `role=user`、作者 `unknown`、依据为 `sdk_unattributed` 或 `t3_unattributed` 的事件，其余一概不动。
  - 命中的 `message_id` 写入事件的 `vendor_meta.t3_message_id`。`claimed` 是该会话以往命中的 `message_id → dedupe_key`，由 `TruthStore::t3_claims(provider, native_session_id, from_ms, to_ms)` 提供；一条 T3 消息只能属于一个 `dedupe_key`，同一事件重算时可以再次用它自己的那条。
  - 批内先做 `client_id` 直接命中，再做全文相等，最后做包含；每一类中按时间差从小到大分配，时间差相同按 `message_id`。
  - 全文相等的候选若判定结果不同（一条来自真人，一条来自 Agent），不选，记 `t3_ambiguous`，作者保持 `unknown`。
  - `client_id` 命中但两边文字既不相等也不互相包含时，视为未命中。
  - 包含命中时，原生文本中 T3 原文以外的部分与原有 `quoted_spans` 合并。
  - 会话标题、父会话由 `T3Session` 补到 `SessionMeta` 中空缺的字段；`workspace_root` 交给 `ensure_project` 的 `t3_workspace`。
- T3 不可用不影响入库：作者保持 `unknown`，24 小时内的重算由 M4 负责。

## 4. 里程碑验收

### M1
core：`redact`、`lexical`（仅 CJK 判断与分词）、`quote`（归一化、句界、意图词）、`trust` 修订、`bootstrap` 渲染、规范哈希编码。store：Schema 修订、随机密钥、§3.3 全部状态迁移、幂等与去重、`bootstrap` 查询。

必须有的测试：

- §3.1 每一行至少中英文各一例；§3.3 每一行与每个返回分支。
- 拒绝分支断言**零写入**：比较关键表的完整行快照与 `total_changes()`，不能只比行数。
- **组合序列**：用多个固定种子（合计不少于 2000 步），并断言每条关键路径都真的走到过：自动升格、锁定后迟到核验、已锁定的 `human_verbatim`、对受保护目标应用与拒绝取代、证据失效撤销、复核 `stale`；任一计数为零即失败。随机生成 `remember / 核验 / pin / unpin / approve / dismiss / revoke / archive / restore / 取代 / 事件变更` 序列，每一步后断言不变量：`bootstrap` 中的 `verbatim` 内容必为当前有效真人事件的完整句子；未经人类动作，`human_approved` 的 `effective` 不变且不会从 `bootstrap` 消失；`pinned` 期间 `effective` 不变，**人类操作也不例外**（`revoke` 与证据失效撤销除外，且必须同时解除锁定）；`bootstrap` 每一条的标题、正文、立场、时间都逐字段等于其 `effective` 版本；`human_verbatim` 的厂商、会话、项目、时间窗独立核对；每个待审项都能用公开接口处理掉，且处理后消失；Agent 提供的标题只在 `human_approved` 或 `policy_override` 下出现。
- `bootstrap` 预算在随机输入与极大预算下不超、不溢出；标签闭合逃逸。
- 脱敏：各类凭据与上述每个边界例子；随机拼接的幂等性；长凭据不漏尾；偏移映射；64 KiB 恶意重复输入在 debug 构建下 1 秒内完成。
- 两条仅字段切分不同的输入哈希不同；关键查询的 `EXPLAIN QUERY PLAN` 不出现全表扫描。

### M2a
§3.8、§3.9、§3.10 的真相库部分。必须有的测试：

- 入库：游标冲突零写入；同一批重放零变化（比较关键表完整快照与 `total_changes()`）；分叉共享事件只存一条、关联多条；版本升降与作者晚到的每个分支；单条失败不影响其余；issue 不含原文；凭据在库文件中按字节搜索不到。
- 崩溃注入：在事务的每个写步骤之后丢弃连接并重开，状态要么完全是前一批，要么完全是后一批。
- 项目：别名优先级、冲突、归一化、最长路径前缀（`/a/bc` 不匹配 `/a/b`）、回填、合并链与成环。
- 证据：三种 `scope` 的每个结果；迟到日志使 `unmatched` 变 `matched` 并升格；24 小时边界；会话归类后重试；重复调用为空操作。
- 硬删除：四类目标；墓碑阻止重扫复活（事件级、会话级、分叉副本、记忆级）；预览与执行结果一致；取代关系的处理；`quote` 副本清除；`store.db` 与 WAL 字节残留扫描。
- **随机组合**：在 M1 的随机测试里加入入库、重放、归类、核验、硬删除。每步后除原有不变量外再断言：被删内容（事件原文、记忆正文）不在任何表的任何文本列中（列在「保留」中的记忆除外；列名从 `pragma table_info` 动态枚举）；墓碑对应的内容不会重新出现；每条事件至少有一个会话关联；`change_log` 覆盖了每个发生变化的实体。
- 关键查询的 `EXPLAIN QUERY PLAN` 不出现对 `events`、`session_events`、`sessions` 的全表扫描（硬删除按 `quote` 反查记忆允许扫描 `memory_evidence`）。

### M2b
§3.6、§3.7、§3.11 与 §3.10 收尾。必须有的测试：

- **索引**：对随机操作序列（复用 M2a 随机测试的动作：入库、归类、升级、写记忆、审批、归档、取代、硬删除），每若干步比较增量结果与全新重建结果逐行相等；`index.db` 损坏、截断、版本不符、`epoch` 或 `store_id` 不符、`applied_seq` 超前均重建为空并能追平；重建中途失败后重开能重来；只读打开不删文件。
- **检索**：FTS 语法注入（引号、`*`、`NEAR`、列过滤、`OR`、空字节、超长输入）既不报错也不改变语义；中文单字、二元组、混排、标识符、路径、版本号；三种项目范围的隔离（含合并组、未归类、跨项目共享事件）；时间与 `as_of` 边界；档位排序；`head` 与 `effective` 合并；分页不重不漏、换查询被拒；索引落后或含已删实体时不返回任何真相库已没有的内容；`match_quality` 三档。
- **残留**：硬删除并收尾后，对 `<root>` 下全部文件做字节搜索，UTF-8 原文、二元组、标识符词项均不出现（「保留」的记忆与隔离区除外）；收尾每一步注入失败，报告如实且下次重试后完成。
- **打开与备份**：§3.11 每条分支；备份途中有并发写入；备份损坏时拒绝恢复且旧库不变；恢复后 `store_epoch` 变化使旧索引重建；墓碑随备份恢复仍然有效；轮换只删符合命名的普通文件；权限位。
- 用 10 万事件的项目测一次硬删除的持锁时间，记录数字。

### M3
§3.12 与 `VENDOR_FORMATS.md`。合成样本覆盖 `fixtures/README.md` 清单与作者判定表每一行。必须有的测试：

- 每份样本：在每个字节位置截断后分两次读取、每批 1–4 个事件并每批重新打开，结果都与一次读完相同（共用检查 `testkit::assert_interruptions_change_nothing`）。
- 每份样本的完整输出逐字段断言，不能只比数量。
- 每个厂商：随机改坏样本的字节、删行、换字段类型，不得崩溃，不得把任何事件判为 `human`（原本就是 `human` 的除外）。
- 超长行跳过；`.jsonl` 移动并变为 `.jsonl.zst` 后续读，键与内容不变；超大的工具输出不进内存中的事件。
- T3：判定表每一行；同文多条的一对一分配；重算幂等；同一会话对应多个线程；Schema 漂移、库被独占锁住、库不存在、行内 JSON 损坏时整体或单条降级为 `unknown`，且 200 ms 内返回。
- 性能（release，手动基准）：解析吞吐不低于 100 MB/s；1 GB 文件的峰值内存不超过 200 MB。

适配器约定（来自 M2a）：解析器升级而重扫时带上 T3 信息，否则较新的版本会把作者改回 `unknown`。

T3 读取需要 SQLite，而 adapters 不得依赖 `rusqlite`，所以拆成上面三处，由 daemon 组装。从日志到真相库的端到端测试放在 M4。

### M4
单写线程 + 只读连接池；采集批次不超过 200 事件，`remember` 优先；`notify` 唤醒 + 60 s `stat` 对账；`/v1/agent/*` 与 `/v1/human/*` 路由分离；请求体上限；`Host` 校验；`setsid` 按需拉起与环境白名单；每日备份；`IndexStore::open` 含 `quick_check`，大库上较慢，`bootstrap` 与写入不得等它；索引被重建（`Recreated` 或 `catch_up` 返回 `rebuilt_from_mismatch`）后，只读连接须重新打开；修正 `hello` 用 `max()` 掩盖真实 Schema 版本的问题。证据核验由 `change_log` 推进：记下已核验到的 `seq`，重启后从那里补做，避免入库提交后中断而漏掉已绑定证据的复核；事件 ID 每 200 个一组调用。`author_rule_version` 升级触发的重扫须等 T3 可读时再做，否则已知作者会被改成 `unknown`。入库前先 `ensure_project`；`cwd` 为 `/` 或用户主目录时不建别名，否则其下所有目录都会归到同一项目。适配器不跟随符号链接，所以厂商主目录（如 `~/.codex`）本身是链接时，须先解析成真实路径再传给适配器。

### M5
工具逐个注册；`ambiguous_project`；Codex 无会话 ID 降级；`EPERM` 提示；Hook 总时限 1.5 s 且任何失败都静默放行、退出码 0；`setup` 的备份账本、`--dry-run` 与还原；人类命令要求交互终端确认。

### M6
路线图五条强制门禁各有一个端到端测试；评测运行器输出 `evals/README.md` 全部指标；P0-5 与 P0-6 需要用户参与。

M4–M6 的接口细节在开工前依据前序实际代码补充到本文。

**文本规则待评估清单**（M1 冻结后记录，用真实数据的命中率决定是否处理）：

- 漏判：不像随机串的口令出现在 Markdown 表格、`密码 值`、`-p值`、`setenv('KEY', '值')` 中；`postgres://u:12345/…@h` 中以数字开头的密码；百分号编码后放进 URL 参数的 URL 凭据；`curl.exe`；非 ASCII 字母组成的令牌；随机串后面不加分隔、直接粘上普通字母或另一个密钥词，使整个片段不再像随机串。
- 误判：密码类键名后接类型声明，如 `password: ::windows_sys::core::PWSTR`。基线：712 MB 公开 Rust 依赖源码，1565 万行中改动 3418 行（约 0.02%）。两层结构后不得超过 0.05%。
- 引号写坏的认证头：外层引号内夹着未转义的同种引号，如 `"Authorization: Basic "kiwi5""`，内层的凭据可能留下。
- 键值写法紧贴：前一个无引号的值与后一个键名之间没有空白，如 `password=abc1234567&token="口令"`、`password=abc1234567;--api_key 口令`，后一个键名被当成前一个值的一部分，后一个值又不像随机串时会留下。
- 不收敛拒绝：把残缺头与凭据片段在同一行重复十几次的极端输入，偶尔在 8 轮内不收敛（随机构造 90 万条中 3 条），该条事件按脱敏失败跳过（不泄漏，但会丢这条日志）。
- 门控误拒：列表项逐条引用、整句带引号、句内代码含标点等正常要求停在 `proposed`。用真实数据统计误拒率，再决定是否放宽。
