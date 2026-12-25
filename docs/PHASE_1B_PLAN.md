# Phase 1B 实施方案

> 方案：Claude Opus 5.6 · 实施：Gemini Neon（high） · 审查：GPT-6.3 Astra（high）
> 沿用 [PHASE_1A_PLAN](PHASE_1A_PLAN.md) §2 的全局约定与「前期的取舍」。与上位文档冲突时以本文为准，并在同一步内回写。

## 1. 分步

| # | 内容 | 状态 |
| :-: | :--- | :-: |
| B1 | 真机收尾与日常可用：Codex 新条目、`setup` 安装程序与更新、`launchd` 自启、导入 Claude 自己的记忆、`undo-session` | 代码完成，待装到真机 |
| B2 | 检索质量：题库补到 100 道（含盲测集）、减少无关内容、比较中英文一起搜与只搜一种语言 | 未开始 |
| B3 | 向量检索：只在 B2 之后仍明显找不到时做，优先只用本机模型 | 未定 |

真实数据已经入库：`0001_init.sql` 不得再改，只能追加迁移（`AGENTS.md` 第 4 条）。

## 2. B1 设计

### 2.1 Codex 解析器

真机日志里 11 条 issue 的来历（2026-12-25 查明，只看结构）：

| 现象 | 条数 | 处理 |
| :--- | :-: | :--- |
| `item_completed/ContextCompaction`（`item` 只有 `type` 与 `id`） | 4 | 静默跳过。不结束动作组：结束会改变已入库动作组的键 |
| `UserMessage` 的 `content[]` 里有 `local_image`（`type`、`path`） | 6 | 静默跳过该块，不记路径；文本照常入库 |
| `unexpected_shape` | 1 | `client_id` 长 241 字符，超过短字段的 200 上限，**整条用户消息因此没有入库**。它是 T3 Code 里回答提问时生成的 ID，与 T3 库中的 `message_id` 相同 |

- `client_id` 单独放宽到 512 字符。更长或类型不对时只丢掉 `client_id`，消息照常入库；若会话由 T3 Code 托管，作者依据记 `client_id_conflict`（仍是 `unknown`）：ID 读不懂，就不能再按文字去认。
- **动作组的划分与版本 1 完全相同**。键的规则永远不变（`PHASE_1A_PLAN.md` §3.13）：补回的用户消息若把旧组切成两半，后一半就有了新键，用户删掉旧组时留下的墓碑拦不住它，已删的动作会复活。所以，版本 1 会整行判坏的用户消息（任一处 `client_id` 类型不对或超过 200 字符）**不结束动作组**：消息先暂存，等该组照原来的条件结束时，与它在同一批里一起交付，不能从中间切开；组还开着时游标仍停在组的开头。这种行与 `ContextCompaction` 照旧计入一个组允许的问题行数，否则组的边界也会变。代价是这类消息前后的动作仍记在同一组里。
- `PARSER_VERSION`（Codex）升到 2，已读过的日志会从头重读，补回漏掉的消息。`author_rule_version` 不变：已入库消息的作者判定没有变。
- 从头重读的第一批，在同一事务里删除该来源 `parser_version` 更低的 issue，否则修好之后 `status` 还会报旧问题直到过期。

### 2.2 迁移机制

- `STORE_SCHEMA_VERSION = 2`，新增 `migrations/0002_memory_imports.sql`。新库依次执行全部脚本；旧库从 `user_version + 1` 起执行，全部脚本与 `user_version` 在同一个 `IMMEDIATE` 事务里提交，中途被杀等于没有升级。
- 升级已有的库之前，先用 `create_backup` 做一份正式备份；备份没有成功就不升级，报错退出，不动原库。待收尾的硬删除照旧由备份里的标记带过去。
- 只读打开（`doctor`、`eval`）遇到较旧的版本照常读，不升级。恢复旧版本的备份后，下次打开时升级。
- 测试用一份由 `0001` 单独建成、装有各类数据的旧库升级，核对原有各表逐行不变。

```sql
CREATE TABLE memory_imports (
    source TEXT NOT NULL CHECK (length(source) BETWEEN 1 AND 32 AND source NOT GLOB '*[^a-z0-9_]*'),
    locator_hmac BLOB NOT NULL CHECK (length(locator_hmac) = 32),
    content_hmac BLOB NOT NULL CHECK (length(content_hmac) = 32),
    -- NULL: that memory was hard-deleted, or must not come in. The file is never imported again.
    memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (source, locator_hmac)
) STRICT, WITHOUT ROWID;
CREATE INDEX ix_memory_imports_memory ON memory_imports(memory_id) WHERE memory_id IS NOT NULL;
```

两个 HMAC 用 `tombstone_hmac_key`，各有自己的域前缀。只存 HMAC：文件名往往就是内容摘要，硬删除之后不能留在库里。

### 2.3 导入 Claude 自己的记忆

Claude 常把「记住……」写进自己的记忆文件，而不调用 `remember`。`memoryd` 只读地把这些文件收进来当提案，由人审批；**绝不写回、改名或删除**它们。格式见 `VENDOR_FORMATS.md` §1.1。

- **发现**（`adapters::claude_memory`）：`<claude_home>/projects/<目录>/memory/*.md`，不含 `MEMORY.md`（索引）与子目录；不跟随符号链接，打开时沿用 `scan` 的逐级核对。单个文件最多读 64 KiB。每轮至多 5000 个。
- **解析**：手写的小解析器，只认实测到的头部写法，不引入 YAML 库。标题取 `description`，为空或超过 200 字符时取 `name`；正文是头部之后的全部文字；两者先剥除 `<siltbed_memory>`，防止我们注入的内容又被当成新记忆收回来。`type`：`feedback` → `preference`，其余与认不出的 → `fact`。`originSessionId` 合规时作为 `native_session_id`。
- **写入**：`actor = Agent`、`provider = claude_code`、`scope = project`、`lifecycle = durable`、无 `topic_key`、无 `quote`（因此永远不会自动升格）、`reason` 固定为 `Imported from Claude Code memory`。脱敏、长度与墓碑检查与 `remember` 完全相同，不另写一套。
- **归属**：目录名是项目路径中每个非 `[A-Za-z0-9]` 字符换成 `-` 的结果，不可逆。用同样的规则编码库里全部 `cwd`、`t3_workspace` 与 `git_common_dir`（去掉末尾 `/.git`）别名来比，沿 `merged_into` 之后恰好对上一个项目才导入；对不上或多于一个就跳过，每轮再试。不为它登记新项目。首次导入时，在写事务里按目录名**重新核对一遍**归属（与采集时用同一个函数）：排队期间项目可能已被硬删除或合并，不再恰好对上一个、或对上的已不是采集时那个项目，就零写入，计入 `project_unknown`，下一轮再试。
- **每个文件对应一条记忆**，`TruthStore::import_memory` 在**一个事务**里读 `memory_imports`、写版本、更新该行：

| 情形 | 结果 |
| :--- | :--- |
| 没有记录 | 新建提案；内容与某条活跃记忆重复（`Duplicate`）则指向那一条 |
| 记录的 `memory_id` 为空 | `Blocked`，零写入，内容改了也不再导入 |
| `content_hmac` 相同 | `Unchanged`，零写入。驳回、归档、撤销之后文件没变就不会再出现 |
| 内容变了 | 以当前 `head` 为 `expected_version` 提交新提案，已生效的版本不受影响 |
| 内容变了，但记忆已锁定、归档或被取代 | 只更新 `content_hmac`，不写版本 |
| 命中墓碑（会话或记忆已被硬删除） | 记一行 `memory_id = NULL`，以后不再试 |
| 校验不通过（如正文超过 16 KiB） | 零写入，计入跳过，不截断 |

- **时机**：每轮采集在作者判定之后、核验之前。文件修改后满 5 分钟才导入，免得 Claude 连续改写时留下一串版本。内存里记住 `(长度, 修改时间)`，没变的文件不再读。文件被 Claude 删除时，已导入的记忆不动。
- 单个文件出错不影响本轮。`status` 列出文件数与各类跳过的数量（`project_unknown`、`too_large`、`invalid_format`、`blocked`、`unreadable`、`rejected`），不列文件名。

### 2.4 `undo-session`

`silt undo-session <厂商>:<会话 ID> [--reason …]`：撤销某次会话写入的记忆。必须在交互终端里运行，先列出将做什么，回答 `y` 才执行。

- **可撤销的版本**（下称 U）：`author_kind = agent`，厂商与会话相符，并且没有被人确认。「被人确认」指这个版本最近一次人的决定（`approve`、`pin`、`revoke`、`dismiss`）是 `approve` 或 `pin`。人写的、人确认过的版本一律不动。
- 导入的 Claude 记忆带着原会话 ID，因此同样会被撤销。
- 逐条记忆处理，`head` 与 `effective` 都不属于 U 时不改，只列出：

| 现状 | 处理 |
| :--- | :--- |
| `effective` ∈ U | 先撤销生效（`revoke`，actor=human，该版本从此不再自动升格） |
| `head` ∈ U，沿 `base_version_id` 往回找不到 U 以外的版本 | 归档整条记忆 |
| `head` ∈ U，找得到（最近的一个记作 B），撤销后仍有 `effective` | 驳回 `head`；已生效的内容照旧 |
| `head` ∈ U，找得到 B，撤销后没有 `effective` | 驳回 `head`，再写一个**补偿版本**：内容、类别、立场、有效期、`refs` 与来源（厂商、会话、分支）都照抄 B，`base_version_id` 为原 `head`，没有 `quote`，状态 `proposed`。B 最近一次人的决定是 `dismiss` 或 `revoke`、或 B 已过期时不写。B 就是被撤销会话自己写的（因人确认过才不在 U）时，补偿版本不带厂商与会话，否则它会落回 U，每次执行都再写一版 |
| `head` ∉ U | 后来的修改保留，`head` 不动 |
| `head` ∈ U 但早已驳回，也没有别的可做 | 不动，只列出（`already_dismissed`） |
| 记忆已归档或已被取代 | 不动，只列出 |

- **补偿版本不带来信任**：它一律待审。以前靠 `human_verbatim` 生效的 B 因此要由人再批准一次，预览里标明 `needs_approval`。撤销不能顺带替人批准别的内容。
- **取代**：U 中的版本声明取代过某条记忆、且是 Agent 触发的（`apply_supersede`，actor=agent），而目标此刻仍被它取代 → 恢复目标。目标的 `topic_key` 已被别的记忆占用时不恢复，列出冲突。先处理归档再恢复，这样它让出的 `topic_key` 可以还给目标。目标已归档的不恢复。同一会话连环取代（A ← B ← C，B、C 都属于 U）时一次处理完：B、C 归档，A 恢复，不能留下要再撤销一次的 B。
- 会话归档过别的记忆不在撤销之列：审计里没有记会话，无从得知。
- **预览与执行共用一个规划函数**，`plan_token` 覆盖目标、每条列出的记忆的完整状态（`head_state`、生效依据、锁定、归档、被取代，以及最近一条审计的序号）与将做的每一步；执行时在写任务里重新规划，不同则返回 `PlanChanged` 与新的预览，零写入。若变成已没有可撤销的内容，返回 `NothingToUndo`，同样零写入。全部改动在一个事务里。没有可撤销的内容返回 `NothingToUndo`，附上没动的记忆与原因。再执行一次就是 `NothingToUndo`。
- 审计用现有动作，理由固定为 `undo_session`，加上用户给的理由；不改 Schema。
- 路由：`/v1/human/undo_session_plan`、`/v1/human/undo_session`，只在 `HumanApi`，MCP 看不到。只增加路由，`RPC_VERSION` 不变：升高它会让仍在运行的旧 MCP 进程全部不可用。

### 2.5 `setup`：安装程序与更新

- `setup` 把运行中的程序复制到 `<root>/programs/silt-<SHA-256 前 16 位>`（0700，临时文件加改名），运行一次 `--version` 确认能用，再把 `<root>/bin/silt` 原子地指过去。从此与编译目录、`~/.cargo/bin` 无关。内容相同则零改动。
- **更新**就是用新程序再运行一次 `setup`：`cargo build --release && target/release/silt setup`。程序有变化时：换链接 → 请旧的守护进程关闭 → 原来在运行就用新程序拉起。关不掉时如实报告，并提示 `silt stop`。
- 不在原文件上覆盖写：macOS 会杀掉正在运行的、文件被改过的程序。保留现在与上一个版本，其余符合命名规则的普通文件删除。
- **同一个数据目录同时只能有一个 `setup` 在写**：确认之后、动手之前对 `<root>/run/setup.lock` 取独占锁，拿不到就报「另一个 setup 正在运行」并退出；拿到后重新生成计划，与刚才确认的不同就零写入并请用户重来。否则两次更新交错，各自清理旧程序时会删掉对方刚装的，`bin/silt` 变成断链。`--dry-run` 不取锁。
- 从调试构建安装时在计划里警告。`PATH` 上的 `silt` 不是装好的这一份时，提示怎样改成链接，不替用户改。
- `--uninstall` 照旧保留 `<root>/bin/silt` 与程序，因为库还在。
- 一个客户端都没检测到时，也照样安装程序与链接：人自己的命令行和自启都要用。

### 2.6 `launchd` 开机自启（仅 macOS）

- `silt setup --autostart on|off`；不写就不改变现状，但文件已在而内容与现在应有的不同（过时或被手改过）时，先备份再更新，计划里会写明。`--uninstall` 一并移除。文件一致但用户自己 `bootout` 过的，不写参数时不重新加载，要明确 `--autostart on`。其他系统上返回「不支持」。
- 文件：`~/Library/LaunchAgents/io.github.wjiajian.siltbed.memoryd.plist`（0644）。运行 `<root>/bin/silt daemon --detached`，`RunAtLoad`，`WorkingDirectory = <root>`，`ProcessType = Interactive`（与按需拉起的进程一样不被限速，Hook 只有 1.5 s）。
- plist 的位置若是符号链接或不是普通文件，一律报告冲突，不写也不删，写入前再核对一次：它可能指向用户的别的文件。
- **不设 `KeepAlive`**：已有守护进程时 `--detached` 安静退出；真相库打不开时反复重启没有意义；意外退出后，下一次 Agent 会话本来就会按需拉起。`--detached` 只换会话、不派生子进程，`launchd` 管着的就是守护进程本身，不会因为父进程先退出而被清理。于是 `silt stop` 之后也不会马上又起来。
- 开启：写文件 → 已加载就先 `launchctl bootout` → 关闭正在运行的守护进程 → `launchctl bootstrap gui/<uid>`。关闭：`bootout` → 内容仍与我们写的完全一样才删除，否则报告。任何一步失败都如实说明，不影响客户端配置。
- `launchctl` 从 `PATH` 找，便于测试替换。**`HOME` 不是系统登记的主目录时，拒绝运行系统自带的 `launchctl`**：否则测试会改动开发者真实的登录会话。
- `doctor` 显示程序版本与路径、自启是否开启、是否已加载。
- **权限（TCC）**：守护进程只读 `~/.claude`、`~/.codex`、`~/.gemini`、`~/.t3` 与自己的目录，都不受 TCC 保护；项目路径只当文字处理，不去访问。按需拉起的进程可能沿用终端或编辑器的授权，`launchd` 拉起的没有，所以守护进程不得依赖受保护的目录。真机对照结果记在 `ROADMAP.md` P0-2。

## 3. B1 验收

- Codex：三种现象各有手工样本；旧版本读过的来源升级后补回漏掉的消息，旧 issue 消失，其余事件与动作组不变。
- 迁移：旧库升级后各表逐行不变；升级前有备份；提交前被杀，重新打开仍能升级；`0001_init.sql` 与上一版逐字节相同。
- 导入：上表每一行各有测试；硬删除后无论文件变不变、重启、重建索引都不回来；`<root>` 下按字节搜不到被删记忆的文件名与内容；Claude 目录里没有任何文件被改动；待审内容不进 `bootstrap`。
- `undo-session`：上表每一行各有测试；人批准过、锁定过、亲手写的内容前后完全相同；重复执行零写入；预览后有变化则零写入。
- `setup`：首次安装、更新、重复运行、复制或自检失败时不换链接；更新后守护进程确实是新程序；自启的开、关、内容过时、被用户改过。全部用假的 `launchctl` 与临时 `HOME`。
- 真机（用户同意后）：用真实库的副本跑一遍升级与重读，再更新本机程序。

**副本试跑（2026-12-25，已通过）**：用当天的备份升级到版本 2，升级前自动生成了备份。重读后 11 条旧 issue 全部消失，补回 1 条长 `client_id` 的消息（判为 `unknown`）；旧事件、关联与动作组一条不少、一字不变。36 个 Claude 记忆文件导入 33 条，全部待审、没有一条生效；2 个对不上项目，1 个超过 16 KiB，均按规则跳过。再扫一遍零写入，Claude 目录没有任何改动。本机程序尚未更新，自启尚未在真机上开启。

**审查**：一轮，5 个阻塞问题（重读切开动作组使已删动作复活、plist 是符号链接时覆盖别的文件、两次 `setup` 交错成断链、项目硬删除后导入写回、`undo` 令牌不全），都已修复，不再复审。

### 以后再说

- 已导入的记忆被硬删除而文件没变时，`status` 的 `blocked` 要到守护进程重启后才计入；内容不会回来，只是计数晚。
- `setup` 探测守护进程时，凡是 `hello` 失败都当作没在运行，忙到超时的旧进程可能不会被重启；`silt stop` 可以手动解决。
- 新程序改名到位之后才自检，这期间被杀会留下没自检过的文件；切换链接之前会再检一次。
- 恢复「被取代的目标」时，目标自己若已归档就跳过，不提示。
- 换好链接、重启守护进程之前中断，再跑 `setup` 会认为无事可做，旧守护进程继续运行；`silt stop` 可以解决。
- plist 已被手动删掉而服务仍加载时，`--uninstall` 不会发现；`--autostart off` 可以卸下。
- `TruthStore::open` 能直接升级旧库而不备份；守护进程走的是会备份的 `open_or_init_at`，这个入口只有测试在用。
- Claude 记忆文件超过 5000 个时，排在后面的永远轮不到。
- 自启只在 macOS 上编译、测试过，其他系统的「不支持」分支没有实际编译。
