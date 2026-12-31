# 存储与 Schema 设计规范

本文档定义 `store.db`（真相库）与 `index.db`（可重建衍生索引库）的精确表结构、约束、触发器与运行期不变量。可选的向量库 `vectors/<规格哈希>.db` 见 [MODULES_AND_ACCESS.md](MODULES_AND_ACCESS.md) §4.5。

> **迁移纪律**：在首个真实用户数据入库前，[0001_init.sql](../crates/siltbed-store/migrations/0001_init.sql) 可原地迭代；投入真实使用后，仅允许按 `PRAGMA user_version` 递增追加迁移脚本。**2026-12-25 起库里已有真实数据，`0001_init.sql` 不得再改**；`0002_memory_imports.sql` 也已用于真实数据，同样不得再改；`0003`–`0005` 同样不得再改；当前版本为 6（[0006_reflect.sql](../crates/siltbed-store/migrations/0006_reflect.sql)，后台整理的同意与进度，见 [REFLECT_PLAN](REFLECT_PLAN.md) §10.1）。`index.db` 永不做原地迁移，任何元信息不匹配直接整库重建。

---

## 1. 运行期 SQLite 约束

- **最低版本断言**：`siltbed-store` 打开数据库时必须在运行期断言 `sqlite_version >= 3.51.3`（规避 SQLite 3.7.0–3.51.2 WAL 已知低概率损坏缺陷；当前 `rusqlite 0.44` 锁定内置 `3.55.0`）。
- **连接级 PRAGMA（每个连接必设，含只读预检、备份核验与恢复用的连接；统一由 `truth::open_connection` 在第一次查询之前设好）**：
  - `PRAGMA foreign_keys = ON;`
  - `PRAGMA secure_delete = ON;`
  - `PRAGMA temp_store = MEMORY;`（否则语句日志与排序数据会把原文写到系统临时目录，硬删除清不到）
  - `PRAGMA busy_timeout = 5000;`
  - 读写连接与只读连接打开时均校验 `PRAGMA user_version <= STORE_SCHEMA_VERSION`，拒绝高于当前程序版本的数据库。
- **库级 PRAGMA 与写事务**：
  - `store.db`：`PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON;`（L2 精炼记忆丢了无处重建，优先持久化安全；后两项让 macOS 真正写到盘上，在其他系统上不起作用）；切换到 WAL 时若已是 WAL 则跳过，遇到忙锁进行有限重试（总时长 ≤ 5 秒，含 SQLite 自身忙锁等待：切换期间将 `busy_timeout` 设为 `0` 由外层统一计时退避，**每次退避之后、下一次 SQLite 查询或模式切换操作之前再次核对剩余预算，超限即立刻中止且不再发起 SQLite 调用**；结束后无论成败均恢复为 `5000`，仅在恢复成功后才标记已恢复，失败则由 `Drop` 兜底重试）并确认实际模式为 `wal`。
  - 所有写操作使用 `BEGIN IMMEDIATE` 事务；首次初始化迁移在 `IMMEDIATE` 事务内重新读取 `user_version`，防止并发首次打开竞态执行 DDL。
  - 旧版本的库由可写打开（`TruthStore::open_or_init_at`）升级：先做一份经核验的正式备份，做不出就不升级、不启动；再把缺的脚本与 `user_version` 放在同一个 `IMMEDIATE` 事务里提交。只读打开不升级，照常读旧版本。备份按它自己的 `user_version` 核对表结构，旧版本的备份可以恢复，下次打开时再升级。
  - `index.db`：`PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;`（纯衍生可重建）。
- **连接模型**：`memoryd` 内部维护**单写线程 + 有限只读连接池**；启动时通过 `TruthStore::open_or_init` 打开真相库（拒绝在存在历史痕迹时静默新建空库）并执行 `TruthStore::startup_maintenance`（WAL 截断、清理遗留备份临时文件、检查 `meta.purge_cleanup_pending`）；`store.db` 每日定时通过 `VACUUM INTO` 生成经核验的备份并保留最新 7 份，执行人类硬删除（`purge`）后经 `finish_purge` 完成索引追赶、双库 WAL 截断、生成新备份与销毁旧备份。

---

## 2. `store.db` 核心表与关键不变量

完整可执行 DDL 位于 [crates/siltbed-store/migrations/0001_init.sql](../crates/siltbed-store/migrations/0001_init.sql)，关键设计要点如下：

### 2.1 元信息与项目模型（`meta`, `projects`, `project_aliases`）
- `meta` 存放：`store_id`、`store_epoch`（从备份恢复时必须更换，防止旧 `index.db` 误以为自己最新）、`device_id`、`tombstone_hmac_key`（由系统 CSPRNG `getrandom` 生成的 **32 字节**随机密钥，随 `store.db` 同备份，防止密钥单独丢失导致所有墓碑失效复活）、`tombstone_count`（墓碑总数，与墓碑同一事务写入，用来发现新旧页混在一起的库）。
- `projects` 使用不透明 UUID 主键；`kind` 为 `repo | dir | unsorted`；`no_egress`（整个项目禁止任何外发，**`unsorted` 默认 `no_egress = 1`**）与 `allow_l1_sync`（是否允许该项目 L1 上云）独立控制；`merged_into`（建局部索引 `ix_projects_merged_into`）支持用户显式归并重复项目，沿合并链查找限深 16，成环或超深报 `CorruptData`。
- `project_aliases`（建 `ix_project_aliases_project`）映射 `git_remote`（严格结构化解析后去除用户信息与协议差异、`file://` 同样剥除 authority 用户信息、主机名小写、去末尾 `/`，遵循代码托管站惯例的地址再去末尾 `.git`（`file://` 与 SSH 绝对路径是真实目录名，保留），无法明确解析、路径段含 `@`/`://`、含 `?`/`#`，含空白或控制字符（首尾的也算，不先修剪：目录名可以以空格结尾），或 SSH 路径相对于非 `git` 用户主目录的拒绝建别名；SSH 绝对路径保留开头 `/`，见 PHASE_1A_PLAN §3.8）、`git_common_dir`、`t3_workspace`、`cwd`（绝对路径、≤ 4096 字节、折叠连续 `/` 并去末尾 `/`，不解析符号链接；相对 `git_common_dir` 以同请求绝对 `cwd` 为基准按字面拼成绝对路径，无绝对 `cwd` 时忽略；相对 `cwd`/`t3_workspace` 忽略）；**归一前后**任一形式被脱敏器命中的别名绝不入库；`ensure_project` 严格按 `git_remote > git_common_dir > t3_workspace > cwd` 查找并补齐缺失别名，不同别名指向不同项目时列出冲突并**绝不自动合并**；会话 `cwd` 对 `t3_workspace`/`cwd` 别名按**路径分段**以借用切片逐段向上做最长前缀匹配（`"/a/bc"` 不匹配 `"/a/b"`，不一次性分配全部前缀），新增路径别名时通过 `ix_sessions_unassigned_cwd` 回填未归类会话并为其全部事件写 `change_log`（已归类会话不自动改归）。

### 2.2 L1 规范化事件归档（`sources`, `sessions`, `events`, `session_events`, `tombstones`, `ingest_issues`）
- **确定性 `UUIDv8` 主键与批次入库（`ingest_batch`）**：`sessions.id` 由 `(provider, native_session_id)`、`events.id` 由事件的全部内容（`dedupe_key`、正文、作者、引用区间、时间等，`recorded_at` 除外）经带域分隔的长度前缀 SHA-256 截断为 RFC 9562 `UUIDv8` 导出，保证重建后不变。单批归属一个来源 `(provider, locator)`，最多 200 条事件，在单一 `BEGIN IMMEDIATE` 事务内执行游标 JSON 值前值校验（不符返回 `CursorConflict` 零写入）、会话 upsert（一批至多一个会话；非空覆盖、空值不覆盖、`started_at` 取最小、`last_event_at` 取最大、缺失父会话按需建空行、父会话有墓碑则跳过、仅忽略自指与真实成环而不设任意层数上限）、墓碑过滤、批内同一个键按与跨批相同的规则逐次合并、写入缺少的事件、更新关联、清理没有会话再关联的事件、issue 记录与过期清理、游标推进与 `change_log`；重放同一批零写入、`change_log` 零新增。
- **来源字段与游标严控（不放日志内容）**：`sources.locator` 命中脱敏器、或本来就以 `sha256:` 开头时改存 `sha256:<小写十六进制>`（查写一致，防凭据落盘与路径碰撞）；`sources.fingerprint` 仅接受 16–128 位小写十六进制；`sources.last_error` 仅存 `[a-z0-9_]{1,64}` 错误码（CHECK 约束）；`SourceCursor` 只有两个整数 `byte_offset`（行首位置）与 `item`（该行已入库条目数），没有可以携带文字的字段。
- **强制库内脱敏与单条故障隔离**：正文、动作 `kind/tool/target`、会话 `title`/`cwd` 均在 `siltbed-store` 内强制脱敏并按偏移映射换算 `quoted_spans` 与 `t3_quoted_spans`；`cwd` 须为绝对路径 ≤ 4096 字节且归一前后均不被脱敏命中，否则存 `NULL`。事件与会话的 `vendor_meta` 仅接受单层对象，键为 `[A-Za-z0-9_.]{1,64}`，值为数字、布尔、空值或 ≤ 200 字符字符串（`client_id` 为 ≤ 512）；凡不合格式或「键」「值」「`键: "值"`」任一形式命中脱敏器的条目单独丢弃，不影响事件。`author_basis` 须匹配 `[a-z0-9_]{1,64}`。单条事件遇到脱敏失败、标识不合法或区间越界时跳过该条并记录结构化 `ingest_issues`（`redaction_failed`、`invalid_identity`、`invalid_span`），不拖垮整批。
- **会话元数据与 `text_purged_at`（`sessions`）**：记录 `(provider, native_session_id)`、`project_id`（可空，未归类按 `unsorted` 外发策略处理）、`parent_session_id`（建局部索引 `ix_sessions_parent`）、脱敏后的会话标题 `title`、工作目录 `cwd`（建未归类局部索引 `ix_sessions_unassigned_cwd`）、`vendor_meta`、时间范围与 `text_purged_at INTEGER`。任一事件被硬删除或入库命中事件墓碑时，清空所在会话的 `title` 与 `vendor_meta`、删除它的 `ingest_issues` 并写入 `text_purged_at`，此后该会话永不再接受这两个字段与适配器传来的 issue（重放仍零变化）。
- **不可变的事件（`events`）**：一行是「一份日志怎样说一条消息」，写入后不再改变；内容哈希覆盖 `(role, 脱敏后 text, 脱敏后 actions)`。`(provider, dedupe_key)` 标识消息，建普通索引 `ix_events_key(provider, dedupe_key, COALESCE(occurred_at, recorded_at) DESC)` 与 `ix_events_key_id(provider, dedupe_key, id)`，**不唯一**：说法不同的会话各有一行，说法相同的共用一行，后者使按 `id` 读取消息各种读法时无需临时排序。原生事件 ID 优先；缺失原生 ID 时采用稳定来源坐标与内容指纹组合，绝不因两句相同“继续”静默丢消息。建局部索引 `ix_events_verify_candidates(provider, occurred_at, id)` 加速真人候选时间窗查询并消除临时排序。
- **每个会话自己的说法（`session_events`）**：每个会话对每条消息至多关联一行。`parser_version`、`author_rule_version`、`redactor_version` 与 `ordinal`、`inherited`、`source_id` 都在关联上。会话再次读到同一条消息时，任一版本更低则保留原来的；有更高且无更低则采用新说法（作者规则版本与内容都不变时，原来的待定与 T3 结论继续按分量参与比较）；版本全同时，内容或时间不同则保留原来的内容、作者一律改为 `unknown`，并记 `dedupe_content_conflict`；内容相同则作者只会变得更不可信（说是真人的与待定的并存时算待定），只有 T3 的判定能证实待定的、推翻自己先前的结论，日志标出的引用区间总取并集，T3 加上的那些随它的结论一起取舍（完整规则见 PHASE_1A_PLAN §3.8）。采用新说法就改为关联另一行，来自该会话的证据跟着改指新行；来源会话未知且不是 `matched` 的证据，在它的项目里没有会话再关联旧行时也改指新行；旧行没有会话再关联时，其余证据也改指新行，旧行删除。关联的任何变化都写 `change_log(event, upsert)`，删除写 `delete`。
- **纯结构异常记录（`ingest_issues`）**：不含任何原文或脱敏片段列（已取消 `redacted_snippet`）；含 `native_session_id`（适配器必填；不合法时整条只留 `position=invalid`、`reason=invalid_identity` 与长度；建局部索引 `ix_ingest_issues_session` 加速按会话硬删除）、`UNIQUE(source_id, position, reason)` 唯一约束（重复扫描覆盖）及 `ix_ingest_issues_expires` 索引。`reason` 须为 `[a-z0-9_]{1,64}`、`line_type` 为 `[A-Za-z0-9_.:/-]{1,64}`、`shape` ≤ 200 字符且仅含 `[A-Za-z0-9_.:,{}\[\]|?-]`、`position` 为 1–256 可见 ASCII（不符回退 `invalid`；store 自记采用不依赖批次与游标的稳定定位 `event:<会话|#?><#ordinal>`、`session:<会话|?>:<字段>`），TTL 30 天，每次入库顺带清理至多 100 条过期项。
- **作者与引用精细建模**：
  - `author_kind` ∈ `human | agent | harness | compaction | unknown`，辅以 `author_basis`、`author_rule_version` 与原始判定字段白名单 `vendor_meta`，支持规则升级后重算作者。
  - `origin_kind` ∈ `direct | delegated | unknown`；`inherited` 放在多对多关联表 `session_events` 中（同一事件在原会话为直接输入，在分叉会话为继承）。
  - `quoted_spans`（JSON 数组）是日志本身标出的粘贴片段区间，`t3_quoted_spans` 是据 T3 记录认定的包装文字区间；两者都不可用于 `human_verbatim` 验证。分开存放，T3 重新判定时才不会动到日志标出的那些。
- **三层删除墓碑（`tombstones`）**：`target` ∈ `session | event | memory`，存标准 RFC 2104 `HMAC-SHA256`（对域分隔的长度前缀规范编码：`session` 覆盖 `(provider, native_session_id)`、`event` 覆盖 `(provider, dedupe_key)`、`memory` 同时写 `HMAC(memory_id)` 与每个版本的 `HMAC(dedupe_hash)`），防止分叉会话、厂商 JSONL 重扫或 `remember`（含人类写入，命中时在幂等键之后、定位目标之前返回 `RejectedPurged` 且零写入）让已删内容复活。

### 2.3 L2 精炼记忆与双指针版本链（`memories`, `memory_versions`, `memory_reviews`, `memory_evidence`, `memory_refs`, `idempotency_keys`）
- **外部记忆文件的导入记录（`memory_imports`）**：主键 `(source, locator_hmac)`，另有 `content_hmac` 与 `memory_id`。路径与内容只存带密钥的 HMAC（密钥同 `tombstone_hmac_key`），硬删除后不留文件名与原文。记忆被硬删除时 `memory_id` 由外键置空，空值表示这个文件永不再导入。规则见 PHASE_1B_PLAN §2.3。
- **访问策略（`access_policy`）**：只有一行，存 `agent_mode`（`full` / `write_only` / `human_only`）、`require_terminal` 与 `updated_at`。读不出时守护进程按 `human_only` 处理。规则见 [MODULES_AND_ACCESS.md](MODULES_AND_ACCESS.md) §3。
- **双版本指针**：
  - `head_version_id` + `head_state`（`proposed | active | dismissed`）：指向最新一次写入或提议。
  - `effective_version_id` + `effective_basis`（`human_approved | human_verbatim | policy_override`）：指向当前**可自动注入 `bootstrap`** 的生效版本。
  - 这样当 Agent 提交新的 `proposed` 修改时，不会把已获人类批准的 `effective` 版本挤出 `bootstrap`。
  - DB 级 CHECK 强制：
    - `NOT (scope = 'global' AND effective_basis IS 'human_verbatim')`，杜绝 `global` 记忆绕过人类审批自动升格。
    - `(head_state = 'active') = (effective_version_id IS head_version_id)`，保证 `head_state = active` 当且仅当 `head` 与 `effective` 指向同一版本。
    - `pinned_at IS NULL OR effective_version_id IS NOT NULL`，禁止出现无生效版本的悬空锁定态；`pinned` 期间禁止切换 `effective`（人类写入更新或 `approve` 其他版本同样返回 `RejectedPinned` 且零写入，须先解锁；复核当前 `effective` 本身不受限）；任何撤销（人类 `revoke` 或 `daemon` 证据失效撤销）作用于已锁定条目时同步清除 `pinned_at`。
  - `superseded_by` 去掉 `ON DELETE SET NULL`，使用默认外键拒绝删除（RESTRICT）并建非空局部索引 `ix_memories_superseded_by`，防止硬删除取代者时静默复活被取代记忆或撞上 `uq_memories_topic`（硬删除须按 §3.10 显式先归档并清空 `superseded_by`）。
  - `ix_memories_boot` 局部索引定义在 `memories(scope, ifnull(project_id, ''))` 上并带活跃过滤谓词，覆盖活跃的已生效 `durable` 记忆与未驳回（`effective_version_id IS NOT NULL OR (lifecycle = 'handoff' AND head_state = 'proposed')`）的 `handoff` 记忆；`bootstrap` 查询与该局部索引谓词严格对齐，避免全表扫描。
  - 待审队列、核验与硬删除配套局部索引：`ix_memories_proposed`、`ix_memories_project`、`ix_reviews_memory(memory_id, seq DESC)`、`ix_reviews_propose_archive`、`ix_reviews_version_action`、`ix_mv_supersedes`、`ix_mv_origin_project`、`ix_mv_provider_recorded`、`ix_evidence_stale`、`ix_evidence_pending`。
- **版本级过期与来源外发（`memory_versions.expires_at` / `origin_project_id`）**：
  - `expires_at` 与 `origin_project_id` 存于 `memory_versions` 而非 `memories`：未审批的新版本无法让已生效旧版本提前过期或续期；`bootstrap` 仅按所选版本自身的 `expires_at` 过滤；`memory_versions_handoff_expiry`、`memories_handoff_expiry` 与 `memories_handoff_expiry_update` 触发器在记忆先写、版本先写（延迟外键事务）与更新 `lifecycle` 等路径下均强制 `handoff` 具备 `expires_at`（未显式指定时默认 `now + 14 天`）。
  - 外发限制按逻辑记忆聚合所有版本来源：任一版本的 `origin_project_id` 对应项目 `no_egress = 1`，或 `scope = 'global'` 存在 `origin_project_id IS NULL` 的版本，整条记忆均按 `no_egress` 处理；`scope = 'project'` 记忆的来源必须等于其所属项目。
- **`topic_key` 不可变与唯一性（避开 SQLite NULL 陷阱）**：
  ```sql
  CREATE UNIQUE INDEX uq_memories_topic
  ON memories(scope, ifnull(project_id, ''), topic_key)
  WHERE topic_key IS NOT NULL AND archived_at IS NULL AND superseded_by IS NULL;
  ```
  `topic_key` 属于记忆本身的不可变属性，更新时传入不同值返回校验错误；未带 `expected_version` 撞上已有活跃 `topic_key` 时返回 `topic_conflict` 与当前版本，不静默覆写；`restore` 同时适用于已归档与已被取代的记忆，遇到 `topic_key` 被占用同样返回 `topic_conflict`。
- **不可变版本链与真双时间（`memory_versions`）**：
  - `memory_versions.id` 使用全局唯一 UUIDv7（非自增整数，兼容多设备并发）；`base_version_id` 记录因果前置版本；`BEFORE UPDATE` 触发器强制版本表不可变。
  - 每条版本记录写入理由 `reason TEXT NOT NULL`、可选分支 `git_branch TEXT`（不满足 `[A-Za-z0-9._/-]{1,200}` 或被脱敏器命中时存 `NULL`）、来源项目 `origin_project_id`、版本过期时间 `expires_at` 与脱敏引擎版本 `redactor_version INTEGER NOT NULL`。
  - `scope`、`project_id`、`lifecycle`、`topic_key` 为逻辑记忆不可变属性，更新时不得修改。
  - 标识字段校验：`provider` 匹配 `[a-z][a-z0-9_]{0,31}`、`native_session_id` 匹配 `[A-Za-z0-9._:-]{1,128}`、`topic_key` 匹配 `[a-z0-9][a-z0-9._/-]{0,127}`，不匹配或被脱敏器命中即返回校验错误且错误不回显原值。所有文本字段拒绝 NUL；标题另拒绝其他控制字符。
  - 输入硬上限（超限返回校验错误、不静默截断）：标题 ≤ 200 字符、正文 ≤ 16 KiB、`reason` ≤ 500 字符、`quote` ≤ 4 KiB、`refs` ≤ 32 个。所有自由文本入库前强制经过 `siltbed-core::redact`，脱敏失败则整事务拒绝写入。
  - `stance`（`affirmed | rejected`）把“被否决的技术方案”与审核状态 `dismissed` 彻底分离。
  - **真双时间**：`valid_from` / `valid_to`（左闭右开事实有效期，带 `valid_to > valid_from` 约束）与 `recorded_at`（系统获知时间，配合不可变版本链还原历史认知 `known_at`）。
  - **长度前缀规范哈希与活跃去重**：
    - `content_hash`（覆盖 `category, stance, title, body, valid_from, valid_to, expires_at`）与 `dedupe_hash`（普通索引 `ix_mv_dedupe_hash`、**非 `UNIQUE`**，覆盖 `provider, native_session_id, scope, project_id, topic_key, memory_id, base_version_id, supersedes_memory_id, origin_project_id, category, stance, lifecycle, title, body, quote, 排序去重后的 refs, valid_from, valid_to, 请求中的 expires_at`）均使用带 8 字节长度前缀与可选字段存在标记的规范编码 + SHA-256。
    - 写入判定顺序：校验与脱敏 → 幂等键 → 定位目标 → 权限（归档、被取代、锁定）→ 活跃去重 → 冲突校验 → 写入。去重仅命中**此刻仍是**目标记忆 `head` 或 `effective` 且未归档未被取代的版本，不以历史版本掩盖真实冲突，且允许归档后重新创建相同内容；`Written`、`Duplicate` 与 `IdempotentReplay` 共用同一版本状态结构（`RememberVersionState`），清晰区分所返回版本自身状态（`is_head`、`head_state`、`is_effective`）与当前真正生效的版本（`effective_version_id`、`effective_basis`），避免 Agent 误把待审版本当成已生效。
- **幂等键表（`idempotency_keys`）**：
  - `(provider, native_session_id, project_id, key_hash, request_hash, memory_id, version_id, created_at)`，主键为前四列（按厂商、会话、项目三重隔离，缺失项记空串），建 `ix_idempotency_created` 与外键索引 `ix_idempotency_version`，外键随 `memories` 与 `memory_versions` 级联删除。
  - 库中仅存 `idempotency_key` 的 SHA-256 哈希；逻辑有效期 24 小时，每次成功写入顺带清理至多 100 条过期键（截止时间使用防下溢减法 `checked_sub`，极小时间戳下溢时跳过清理，避免误删新键）。同键同请求哈希返回首次写入的 `RememberVersionState`；同键不同内容返回无 ID 的 `IdempotencyMismatch`；拒绝写入的请求不落键。
- **审计、取代确认与归档提议（`memory_reviews`）**：
  - 主键改为单调自增 `seq INTEGER PRIMARY KEY AUTOINCREMENT`（`id TEXT NOT NULL UNIQUE`），所有「最近一次」判断（如归档提议是否关闭）一律按 `seq DESC` 排序，不受系统时间回退影响；记录可选 `reason TEXT`，支持动作：`approve | dismiss | auto_verify | revoke | pin | unpin | archive | propose_archive | dismiss_archive | apply_supersede | decline_supersede | restore`。
  - DB 级 CHECK 强制动作与执行者匹配：`approve / dismiss / pin / unpin / restore / dismiss_archive / decline_supersede` 仅限 `human`；`auto_verify` 仅限 `daemon`；`revoke` 仅限 `human | daemon`（且应用层仅允许 `daemon` 在 `human_verbatim` 证据失效时撤销，不提供 `daemon` 撤销 `human_approved` / `policy_override` 的入口）；`propose_archive` 仅限 `agent`（已有未处理归档提议时返回 `AlreadyProposed` 且零写入，且**该检查先于归档策略判断**）；`archive` 与 `apply_supersede` 允许 `human | agent`。
  - 人类 `revoke` 过的版本在 `memory_reviews` 留有 `(action='revoke', actor='human')` 审计记录，永久禁止该版本再次自动升格为 `human_verbatim`。人类按会话批量驳回覆盖该会话产生的全部 `proposed` head（**包括已归档与已被取代条目**），避免恢复后旧待办重现。
  - 取代声明须同 `scope` 同 `project_id` 且禁止自指，**不做成环检测**（应用时双方均须未被取代，即各为所在链末端，不可能成环；互相声明取代的待确认条目合法，应用其一后另一方已被取代无法再应用）。版本的取代状态由**唯一统一函数**按序判定「无声明 → `applied`（`apply_supersede` 审计）→ `declined`（`decline_supersede` 审计）→ 目标不存在（视为无声明）→ `pending`」，供门控、审批与待审列表共用；`applied` / `declined` 为永久历史事实，目标被 `restore` 后不会重新变为 `pending`。
  - 目标没有人类 `effective` 且未 `pinned` 时随写入立即 `applied`；否则 Agent 写入产生 `pending` 取代，人类直接写入（`WriteActor::Human`）须携带与 `approve` 相同的 `SupersedeDecision`（缺少返回 `SupersedeConfirmationRequired` 且零写入，不产生 `pending`）。当目标已被第三方取代时，「应用」返回附带当前目标快照（含 `superseded_by`）的 `SupersedeConflict`、「拒绝」照常可用，所有取代拒绝均附带含 `superseded_by` 的 `SupersedeTargetSnapshot` 且零写入，待审项 `pending_supersede` 展示相同快照；若对当前 `effective`（非 `head`）版本调用 `approve`，仅作复核确认（`basis` 置 `human_approved`、清待复核标记、记审计，不改 `head` 且不处理取代），待审项 `PendingReviewItem` 通过 `effective_detail` 公开提供 `effective` 版本的标题、正文、哈希与证据摘要。
- **证据与硬删除联动（`memory_evidence`）**：
  - `quote` 永不上云同步；新增成对字符偏移列 `span_start`、`span_end`（`source_state = 'matched'` 时强制同时具备 `event_id`、`evidence_stamp` 与有效非空区间）、`denial_reasons TEXT`（CHECK 强制为有效 JSON 数组：`json_valid(...) AND json_type(...) = 'array'`）、`gate_version INTEGER`（记录核验当时的门控规则版本，供 `review`/`open` 直接展示而不重新推导）以及 `stale_reviewed_at INTEGER`（用于跟踪 `human_approved` 证据失效/失配后是否已由人类再次 `approve` 完成复核）。
  - `event_id` 表示最近一次绑定的事件，转为 `stale`、`ambiguous`、`unmatched` 时**保留**以供硬删除触发器及 §3.10 检索，仅在 `purged` 时清空；CHECK 强制 `purged` 行中 `event_id`、`quote`、`evidence_stamp`、`span_start`、`span_end`、`denial_reasons`、`gate_version`、`stale_reviewed_at` 全部为 `NULL`。
  - `evidence_stamp` 哈希覆盖 `(dedupe_key, content_hash, author_kind, 两种引用区间合起来)`，来源会话未知而读法有多种时覆盖全部读法以及绑定的是哪一种；存储层将引用定位与 §3.1 门控放行解耦（`handoff` 等非升格路径同样绑定、刷新、改绑与失效，只是永不升格为 `human_verbatim` 且始终仅渲染元信息）；没有「证据已失效」这种断言，存储层内部只有 `recheck_evidence(version_id, ord, now_ms)`（请重新检查）与 `apply_evidence_verification`（核验候选或失配）两种操作，都不公开，两者在写事务内先调用**唯一统一的当前绑定分类函数**判定实时状态：
    - **仍有效**（来源约束成立，且现有合格读法中有一种绑定时的指纹与库中相同，不看 `event_id` 指着哪一行；不是该读法的首选行时只改 `event_id`，不重新过门控）→ 任何输入（含 `recheck_evidence`、`Matched`、`Ambiguous`、`Unmatched`）均为空操作，杜绝迟到/重复通知误撤销已改绑或锁定条目；
    - **指纹变了但原句仍成立**（原事件来源约束成立且引用仍在原文中；已凭 `human_verbatim` 生效的版本还须满足 §3.1 文本条件）→ 原地刷新指纹与区间，保持生效与锁定；若版本仍待审则刷新后照常过一次门控；
    - **已失效** → `apply_evidence_verification` 若提供合格候选则改绑，否则与 `recheck_evidence` 一致将证据标为 `stale`/`ambiguous`/`unmatched`（保留 `event_id`），`human_verbatim` 同事务撤销并同步解除 `pinned_at`（若 `head` 为另一已 `dismissed` 版本则移回被撤销版本置 `proposed`；人类 `revoke` 不适用），`human_approved` 保持生效并进入待审复核；
    - **从未绑定（`pending`）或已失效（`stale`/`ambiguous`/`unmatched` 且非生效 `human_verbatim`）** → `recheck_evidence` 均为零写入空操作（`NoChange`）；批准时本就 `pending` 未命中的证据后续转 `unmatched` 不再提示复核；`stale_reviewed_at` 在 `stale`/`ambiguous`/`unmatched` 间转换时保留，只有重新 `matched` 后再次失效才开启新一轮复核。
  - `bootstrap` 渲染 `human_verbatim` 时在同一读事务内实时重核 `matched`、指纹、`role=user`、`author_kind=human`、`provider`、会话与项目归属（项目级记忆要求会话已归属同项目、`global` 记忆要求会话归属等于 `origin_project_id`）、`[recorded_at - 24h, +2min]` 时间窗、引用一致性与非粘贴区间，任一不符即跳过且绝不回退到 `quote`。已生效 `human_verbatim` 版本的重核仅检验当前证据是否仍然有效，不重新评估首次升格守卫。
  - `source_state = 'purged'` 为不可回退终态（同时由应用层和 `BEFORE UPDATE` 触发器 `memory_evidence_purged_terminal` 强制）；触发器 `events_purge_evidence` 在删除 `events` 前自动把关联 `memory_evidence` 的 `quote`、`evidence_stamp`、`span_start`、`span_end`、`denial_reasons`、`gate_version`、`stale_reviewed_at`、`event_id` 全部置 `NULL` 并标为 `purged`。
  - **自动证据核验**：公开的只有三个入口。`verify_changed_events`（一轮采集结束后调用，按 `meta.verified_seq`（连同那一行的 `nonce` 存为 `verified_nonce`，不符就从头核验）之后的 `change_log` 先枚举完受影响的证据再处理，先处理当前生效版本名下的；重核绑定证据，并按 `ix_mv_provider_recorded` 查找同厂商/会话或项目/时间窗的 `pending`/`unmatched`/`stale` 证据，迟到日志可使 `unmatched` 转为 `matched`）、`verify_written_version`（写入记忆后调用）与 `sweep_evidence`（按 `ix_evidence_pending` 扫描全部 `pending`，满 24 小时无候选标 `unmatched`，时间戳相加溢出视为未满）；一轮正在进行（内存标记，入库与判定收尾时置起，`verify_changed_events` 做完时放下）或还有没核验过的事件变化时后两个不做任何事，留到轮末，使结果不取决于记忆恰好写在哪两批之间；候选查找按 `ix_events_verify_candidates` 走索引并在命中第二条不同消息时立即停止（同一 `(provider, dedupe_key)` 的几种读法算一条）；`ambiguous` 不自动重试，由人决定；按 `(version_id, ord)` 分页；每条证据独立事务，全部复用 `recheck_evidence` 与 `apply_evidence_verification`。
  - **硬删除（`plan_purge` / `purge`）**：支持 `Memory`、`Event`、`Session`、`Project` 四类目标；预览与执行共用同一规划函数，预览逐条列出待删记忆（ID、原因、是否 `pinned`）与保留记忆（ID、原因），均不含正文。`purge` 在单个 `BEGIN IMMEDIATE` 事务内先写墓碑再删行：同在删除范围内的内部 `superseded_by` 清除时同步设置 `archived_at` 避免短暂恢复活跃撞上 `uq_memories_topic`，取代过的存活记忆先归档并清空 `superseded_by`（审计 `actor=daemon, reason='superseder_purged'`）；删除以消息为单位，同一 `(provider, dedupe_key)` 的各种读法一起删；删除事件时按「直接绑定 `event_id`」与「来源相符（会话或经 `merged_into` 归一的项目相同；未归类会话仅看会话）且任一文本字段（标题、正文、`reason`、`refs`、`quote`、非 `daemon` 的审计理由）是事件正文的副本：归一化后相同且 ≥ 8 字符，或互为包含且被包含方按 ASCII 计 1、其他计 2 不低于 16；`refs` 仅在包含整段事件正文时才算」查找相关记忆（按 256 个事件或 1 MiB 分批读事件 + `aho-corasick` 双向多模式匹配，避免全量驻留内存）；相关记忆中经实时核对（复用 §3.9 当前绑定分类）仍有效绑定在其他存活事件上且无证据绑定被删事件的保留并列出（`EvidenceBoundElsewhere`），经人类确认过（有过人类 `approve` 或人类直写版本）的保留并列出（`HumanConfirmedCopy`），两种保留都把受影响证据置终态 `purged` 清空 `quote`，若当前生效版本靠 `human_verbatim` 生效且因此失去证据则同事务撤销并解锁，其余全部硬删（来源为被删项目、含原文且未经人确认的全局记忆也在内）；事件删除同时清空曾关联存活会话的 `title`/`vendor_meta` 并记 `text_purged_at`；被删会话与这些存活会话的 `ingest_issues` 一并清除；被删项目（含合并链归属整组）清空名称与别名并强制 `no_egress = 1, allow_l1_sync = 0` 保留空壳行；提交后在 WAL 模式下执行 `PRAGMA wal_checkpoint(TRUNCATE)` 消除旧 WAL 页残留，未能截断时返回 `wal_truncated=false`。
- **精确关联过滤（`memory_refs`）**：`(version_id, kind, value)`，`kind` ∈ `tag | file | repo | command | symbol | url`（值入库前经脱敏）。
- **索引追赶日志（`change_log`）**：每次修改记忆或事件的事务均同事务递增写入 `seq`（每行带随机数 `nonce`，供索引与核验进度识别自己记的是不是这一行；局部索引 `ix_change_log_event_upserts` 只含 `event/upsert`，用来判断有没有没核验过的事件变化），并返回 `commit_seq` 驱动 `index.db` 异步幂等追赶。

---

## 3. `index.db` 结构与删除零残留

```sql
CREATE TABLE index_meta(
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;
-- 必存键：store_id, store_epoch, applied_seq, applied_nonce, seen_seq, seen_nonce, tokenizer_version, render_version

CREATE TABLE docs(
    docid INTEGER PRIMARY KEY,
    entity TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    version_id TEXT NOT NULL DEFAULT '',
    chunk_no INTEGER NOT NULL,
    char_start INTEGER NOT NULL,
    char_end INTEGER NOT NULL,
    scope TEXT,
    project_id TEXT,
    provider TEXT,
    author_kind TEXT,
    occurred_at INTEGER,
    CHECK ((entity = 'memory' AND docid < 0) OR (entity = 'event' AND docid > 0)),
    UNIQUE(entity, entity_id, version_id, chunk_no)
) STRICT;

CREATE VIRTUAL TABLE docs_fts USING fts5(
    bi,
    uni,
    ident,
    tokenize = "ascii tokenchars '_-./:@#+$'"
);
INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 1);
```

- **分层 `docid` 符号约定**：记忆文档分配负 `docid`（`< 0`），事件文档分配正 `docid`（`> 0`），由 `docs` 的 `CHECK` 约束强制。检索时通过 `docs_fts.rowid < 0` 与 `docs_fts.rowid > 0` 在两层分别取候选，避免大量对话事件把记忆挤出候选池。
- **权限与临时数据隔离**：新建、重建与不匹配重新创建 `index.db` 时均先以 `0600` 权限原子创建（不留对外可读窗口）；每个连接（新建、打开已有、只读、内存）均设置 `PRAGMA temp_store = MEMORY`，防止排序或语句日志落到系统临时目录。
- **为何不用 `contentless_delete` FTS5**：实测 `contentless_delete` 即使开启 `secure-delete` 仍会在索引段残留旧词项；改用普通 FTS5 表 + `secure-delete = 1` + 连接级 `PRAGMA secure_delete = ON`，删除后索引段残留为 0。
- **重建判据**：打开 `index.db` 与硬删除收尾共用同一完整性检查，核对 `store_id`、`store_epoch`、`tokenizer_version`（当前 `INDEX_TOKENIZER_VERSION = 7`，`docs_fts` 采用 `ascii` 分词器仅按空白与非 `tokenchars` ASCII 切分，所有非 ASCII 字节原样入索引；Rust 端逐字符转小写并将 `ς` 统一为 `σ`，使 `fts5vocab` 与 Rust 分词逐项一致；词项按整段原文确定，不受分块或长标点串边界影响，超过 512 字符的不收录，CJK 覆盖扩展 A–J 与假名补充区，排除片假名区的标点 `゠`、`・`，版本号先识别 `[v]digits(.digits)+` 再分别按 512 字符上限过滤，总长超过 512 字符的点分数字串不拆成数字碎片，也不必扫到尽头，整体线性）、`render_version`、`docs_fts` 的 `secure-delete = 1`；`docs` 与 `docs_fts` 的行须一一对应（全文索引里的孤立文档不知道属于谁，硬删除清不到）；`integrity_check(1)` 同时核对普通索引与表（硬删除靠它找文档）、全文索引与其旁存的文字。任一项不符，直接删除并从 `store.db` 重建。只读打开只核对元信息与 Schema（含 `secure-delete = 1`），完整性由写入方负责。
- **索引超前**：断电可能丢掉真相库最后几次提交，之后的新写入又用上同样的序号。`change_log` 每行带随机数 `nonce`，索引记下自己读真相库时最新那一行的序号与随机数（`seen_*`），以及已处理到的那一行的（`applied_*`，防止进度值单独损坏而跳过删除）；每次追赶前核对，真相库里没有其中任何一行或随机数不同，就丢弃索引并重建。硬删除收尾时另外核对 `docs` 中的实体都仍在真相库里。
- **重建失败**：旧文件已删、新库建不出来时，索引保持关闭并报错，下次重建时重新建库，绝不继续使用已从目录中删除的旧文件。

---

## 4. 备份、恢复与损坏

### 4.1 严格打开与痕迹防误建（`open_or_init` / `init_new`）
- **不静默新建空库**：`TruthStore::open_or_init(paths)` 供 daemon 启动使用，按以下分支处理且全程拒绝跟随符号链接：
  - `store.db` 存在且非空：先只读预检（无非空 `store.db-wal` 时采用 `immutable=1` URI 只读探测，避免在错误分支上生成 `-wal`/`-shm` 副作用），校验 SQLite 文件头魔数、`0 < PRAGMA user_version <= STORE_SCHEMA_VERSION` 与必需 `meta` 键（`store_id`、`store_epoch`、`device_id`、32 字节 `tombstone_hmac_key`）；损坏、非数据库或高版本分别返回 `StoreCorrupt` / `UnsupportedSchemaVersion`，绝不改动主库与 WAL（WAL 非空时须经它读取，SQLite 会建不含内容的 `-shm`）。WAL 非空时，在任何 SQLite 连接之前先自行核对 WAL：文件头不对，或第一个不合格的帧起仍有两个或更多盐相同的提交帧，都是 `StoreCorrupt`，不改动也不新建任何文件（SQLite 自己会默默忽略坏掉的部分并在关闭时删除 WAL）。只坏在最后一次提交里的，与断电时没写完分不清：主库还没收到那次提交时，等于它没有发生；检查点已把它写回主库而 WAL 未截断时，新旧页会混在一起，由 `check_purged_content` 发现（墓碑条数须与 `meta.tombstone_count` 相同，且库里没有任何会话、事件键、记忆 ID 有对应的墓碑），在 `startup_maintenance`、`finish_purge` 的第一项改动之前与 `create_backup` 检查来源时执行，不看有没有待收尾标记；不成立即 `StoreCorrupt`（备份为 `SourceCorrupt`），什么都不动。WAL 非空时，打开可写连接之前就用只读连接做这项核对，并确认主库文件自己的 `tombstone_count` 不大于经 WAL 读到的；恢复前对备份也做同样的核对。
  - `store.db` 完好、`user_version=0` 且没有任何表，除 WAL 外也没有其他使用痕迹：上次创建中断，继续创建；若有其他使用痕迹则返回 `StoreMissing`。
  - `store.db` 不存在或长度为 0：检测是否存在任意历史使用痕迹——非空 `store.db-wal`、`index.db`、`<root>/backups/` 下合法命名的普通备份文件、`<root>/vectors/` 下合法命名的向量库文件、或 `<root>/quarantine/` 下任意隔离条目。仅当全部不存在时才以 `0700` 目录与 `0600` 文件（`O_CREAT | O_EXCL`）初始化新库；否则返回 `Err(StoreMissing)` 且零写入，避免空库导致墓碑失效或用户误以为数据丢失。
- **损坏隔离与显式初始化**：
  - `TruthStore::quarantine(paths, now_ms)` 校验 `store.db`、`store.db-wal`、`store.db-shm`、`store.db-journal` 均为 `<root>` 内普通文件（不跟随符号链接），移入 `0700` 权限的 `<root>/quarantine/store-<now_ms>/`（同毫秒冲突依次顺延 `-1`、`-2`，次数不设上限，绝不覆盖已有隔离库）。**四个文件从不分开**：没有 WAL 的旧主库看上去完好，却丢了只写在 WAL 里的硬删除与待收尾标记；恢复后第一次打开在切换 WAL 时中断会留下 `-journal`，它若留在原处，SQLite 会拿它回滚新换上来的库并写坏它。因此先把它们硬链接进隔离区的临时目录（`.store-<数字>-<uuid>`），再把目录改名（到此隔离目录才算成立，且一定齐全），最后从根目录删除，主库最先删；每步 `fsync` 相关目录。中断之后，`open_or_init`、`init_new`、`quarantine`、`restore_backup` 开始时先收拾：根目录有主库则以根目录为准，删掉隔离目录里的链接；没有主库则删掉根目录里属于已隔离那一组的 `-wal`、`-shm`、`-journal`；凡是 `.undo-<uuid>-<原名>` 目录都表示未做完的撤销，不看根目录主库链接数都要接着做完（根目录没有主库且其中仍有 `store.db` 时不动）。只处理名称符合自己格式的目录；撤销已成立的隔离目录时先改名为 `.undo-<uuid>-<原名>`，并在删任何链接前**总是**先 `fsync` `quarantine/`，删完链接后目录为空则删除，非空且不含 `store.db` 时先 `fsync` 该目录再改回原名（被占用则顺延 `-<n>`）并 `fsync` `quarantine/`，含 `store.db` 时不改回正式名称。隔离区或其中要处理的目录读不了、权限不全时报错，什么都不做（第一项改动之前全部查完）。隔离后因痕迹存在，`open_or_init` 仍拒绝自动新建，只能恢复备份或显式调用 `TruthStore::init_new(paths)`；首次建库与恢复备份无论根目录是否本次新建均 `fsync` 其上级目录。
  - `TruthStore::init_new(paths)` 在存在 `store.db` 或残留 `-wal`/`-shm`/`-journal` 时返回 `StoreAlreadyExists` 且零写入；允许在已有 `quarantine/`、`backups/` 或 `index.db` 时创建全新真相库（生成新 `store_id` 触发旧索引重建）。

### 4.2 备份与轮换（`create_backup` / `list_backups` / `rotate_backups`）
- **路径与权限**：正式备份存放在 `<root>/backups/store-<now_ms 13 位>.db`；`<root>` 与 `<root>/backups/` 保持 `0700`（已有目录若对 group/other 开放则收紧 `0077` 位同时保留 owner 位）；无论 `backups/` 是否本次新建，报告成功前均 `fsync` 数据根目录。创建前先用 `O_CREAT | O_EXCL` 以 `0600` 原子预创建同目录临时文件 `.store-<13 位>-<32 位小写 hex>.db.tmp`，再通过参数化 `VACUUM INTO ?1` 写入（SQLite 3.55.0 写入预创建的 0 字节文件并保持 `0600` 权限、保留 `user_version` 与 `meta`、输出为 `DELETE` 日志模式且不含已删除空闲页与未截断 WAL 旧帧，WAL 模式下与并发写连接无锁冲突且得到事务一致快照），绝无对外可读窗口。
- **校验与提交**：备份前先丢掉页缓存，再对真相库执行 `PRAGMA integrity_check(1)`（否则查到的可能是内存中的旧页）并核对墓碑与内容，不通过则返回 `BackupOutcome::SourceCorrupt` 且零文件改动；写入后 `fsync` 临时文件，再以 `immutable=1` 只读打开核对 `integrity_check(1)`（`quick_check` 查不出普通索引与表不一致）、`foreign_key_check`、`user_version`、`store_id`、必需 `meta` 与全部表、索引、触发器的定义（须与迁移脚本建出的一致），全部通过后原子改名并 `fsync` 目录；目标文件名或其 `-wal`/`-shm`/`-journal` 已被占用时时间戳顺延到下一个空闲毫秒，绝不覆盖；任一步骤失败自动清理临时文件。真相库可以是只读连接。
- **轮换与枚举**：`list_backups(paths)` 仅枚举 `<root>/backups/` 内文件名严格匹配 `store-<13 位数字>.db` 的普通文件（跳过符号链接、子目录与临时文件），按时间降序排列；`rotate_backups(paths, keep)`（默认 `keep = 7`）仅删除超出保留数的合法普通备份文件及其 `-wal`/`-shm`/`-journal`，不跟随符号链接。

### 4.3 恢复（`restore_backup`）
- 仅在无 daemon 持锁时由人类命令调用：先只读验证目标备份（拒绝符号链接、目录、空文件、与 `store.db` 同一 inode、旁边有非空 `-wal` 或 `-journal`、位于未完成的隔离目录（`.store-…` 或 `.undo-…`）中或还有其他硬链接（它的 WAL 可能在别处）、损坏页、外键不成立、高版本、缺失 `meta`、表结构与迁移脚本不符），失败零改动；通过后再（尽力只读）获取旧库 `store_epoch` 并计算 `new_epoch = max(old_epoch, backup_epoch) + 1`。
- 将备份流式复制到 `<root>` 下的 `0600` 临时文件 `.store-restore-<32 位小写 hex>.db.tmp`，更新 `meta.store_epoch = new_epoch`、`integrity_check(1)` 并 `fsync`；然后依次删除 `index.db`/`-wal`/`-shm`/`-journal`、把现有 `store.db`/`-wal`/`-shm`/`-journal` 移入 `quarantine/`、`fsync` 根目录、原子 `rename` 切入新库并再次 `fsync`。先删索引：旧库读不出 `epoch` 时，新 `epoch` 可能与旧索引相同，索引若留到最后而中途断电，就会被当成新库的索引。中途 `rename` 失败自动把隔离目录里的旧库移回，同样用硬链接、主库最后出现（即便回滚失败，旧库仍完整保留在 `quarantine/` 可手工找回）；重跑恢复时，根目录里剩下的旧文件（如孤立的 `-wal`）同样先移入隔离区。备份内的 `tombstones` 与 `tombstone_hmac_key` 一并恢复并继续拦截复活。备份若带有 `meta.purge_cleanup_pending`（在硬删除与收尾之间生成），恢复后会照常收尾并删除其他全部备份，由 `RestoreReport.purge_cleanup_pending` 告知。
- 复制出的那份在替换之前先升到当前表结构版本。访问档位取备份与当前库中较严的一个，`require_terminal` 任一为开就为开；当前库不存在或读不出时取最严（`human_only`，且读取命令要求终端），由人用 `silt access` 放开。这样恢复旧备份不会悄悄放宽访问。

### 4.4 硬删除收尾与启动维护（`finish_purge` / `startup_maintenance`）
- **持久化待办标记**：`TruthStore::purge` 在硬删除写事务内同事务写入 `meta.purge_cleanup_pending = now_ms`；`ingest_batch` 因事件墓碑清除了会话先前存下的标题、`vendor_meta` 或 issue 时同样写入，并置 `IngestReport.cleanup_needed`；只有 `finish_purge(truth, index, paths, now_ms)` 全部步骤成功后才清除该键。
- **分步收尾与安全守卫**：先核对 `truth`、`index` 打开的就是 `paths` 里的两个文件（设备号与 inode），不符则报错且不做任何事，墓碑与内容对不上时也一样；没有待办标记时各步均为 `Skipped { nothing_pending }`。之后依次执行「核对 `index.db` 完整（与打开时同一检查，含 `docs_fts` 的 `secure-delete = 1` 与磁盘上记的身份、版本、进度），不通过则重建（删旧索引后 `fsync` 根目录） → `index.catch_up(truth)` 追至最新 → `store.db` 与 `index.db` 各自 `wal_checkpoint(TRUNCATE)` → 清理向量库（当前库删行并截断 WAL，读写出错就整个删掉；其余向量库文件全部删除） → 生成新备份 → 删除其余全部备份、备份旁的 `-wal`/`-shm`/`-journal` 及遗留备份临时文件（只要目录存在即 `fsync`，不只在本次删到文件时）」。新备份的 `meta.purge_cleanup_pending` 保留到旧备份删完，再在副本上清除并原子改名，最后清除真相库里的：提前清除的话，中途恢复它，剩下的旧备份就再也没人删；不清除的话，日后恢复它会再次触发收尾并删掉其他所有备份。前一步失败时，后续仍可安全执行的步骤照常推进，但**新备份未生成成功前绝不删除任何旧备份**；删除旧备份失败时列出未删文件名，目录无法读取时列出目录；动手之后的错误只写进报告，不再以 `Err` 返回。`<root>/quarantine/` 内条目可能含已删原文，绝不自动删除，由报告 `quarantine_entries` 列出交由人类处理；隔离区无法读取时 `quarantine_listed` 为失败并保留待办标记。
- **启动维护**：`TruthStore::startup_maintenance(paths, now_ms)` 先核对墓碑与内容，再执行一次 WAL 截断、清理 `<root>/backups/` 中备份中断、`<root>` 中恢复中断留下的临时文件（名字严格匹配的普通文件，不跟随符号链接；每个都可能是一份完整的库），并返回 `meta.purge_cleanup_pending` 供 daemon 启动与定时任务自动重试未完成的收尾。
