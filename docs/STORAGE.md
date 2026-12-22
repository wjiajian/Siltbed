# 存储与 Schema 设计规范

本文档定义 `store.db`（真相库）与 `index.db`（可重建衍生索引库）的精确表结构、约束、触发器与运行期不变量。

> **迁移纪律**：在首个真实用户数据入库前，[0001_init.sql](../crates/siltbed-store/migrations/0001_init.sql) 可原地迭代；投入真实使用后，仅允许按 `PRAGMA user_version` 递增追加迁移脚本。`index.db` 永不做原地迁移，任何元信息不匹配直接整库重建。

---

## 1. 运行期 SQLite 约束

- **最低版本断言**：`siltbed-store` 打开数据库时必须在运行期断言 `sqlite_version >= 3.51.3`（规避 SQLite 3.7.0–3.51.2 WAL 已知低概率损坏缺陷；当前 `rusqlite 0.44` 锁定内置 `3.55.0`）。
- **连接级 PRAGMA（每个连接必设）**：
  - `PRAGMA foreign_keys = ON;`
  - `PRAGMA secure_delete = ON;`
  - `PRAGMA busy_timeout = 5000;`
- **库级 PRAGMA**：
  - `store.db`：`PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;`（L2 精炼记忆丢了无处重建，优先持久化安全）。
  - `index.db`：`PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;`（纯衍生可重建）。
- **连接模型**：`memoryd` 内部维护**单写线程 + 有限只读连接池**；`store.db` 每日定时备份一份，执行人类硬删除（`purge`）后销毁旧备份并立即重建一份新备份。

---

## 2. `store.db` 核心表与关键不变量

完整可执行 DDL 位于 [crates/siltbed-store/migrations/0001_init.sql](../crates/siltbed-store/migrations/0001_init.sql)，关键设计要点如下：

### 2.1 元信息与项目模型（`meta`, `projects`, `project_aliases`）
- `meta` 存放：`store_id`、`store_epoch`（从备份恢复时必须更换，防止旧 `index.db` 误以为自己最新）、`device_id`、`tombstone_hmac_key`（随 `store.db` 同备份，防止密钥单独丢失导致所有墓碑失效复活）。
- `projects` 使用不透明 UUID 主键；`kind` 为 `repo | dir | unsorted`；`no_egress`（整个项目禁止任何外发，**`unsorted` 默认 `no_egress = 1`**）与 `allow_l1_sync`（是否允许该项目 L1 上云）独立控制；`merged_into` 支持用户显式归并重复项目。
- `project_aliases` 映射 `git_remote`（入库前强制去除 URL 凭据）、`git_common_dir`、`cwd`、`t3_workspace`；非 Git 同名目录绝不自动合并。

### 2.2 L1 规范化事件归档（`sources`, `sessions`, `events`, `session_events`, `tombstones`, `ingest_issues`）
- **最小持久化单位**：`events`（`MessageEvent`），Turn 为检索/展示层按 `session_events(session_id, ordinal)` 重建的视图。
- **幂等键**：`UNIQUE(provider, dedupe_key)`。原生事件 ID 优先；缺失原生 ID 时采用稳定来源坐标与内容指纹组合，绝不因两句相同“继续”静默丢消息。
- **作者与引用精细建模**：
  - `author_kind` ∈ `human | agent | harness | compaction | unknown`，辅以 `author_basis`、`author_rule_version` 与原始判定字段白名单 `vendor_meta`，支持规则升级后重算作者。
  - `origin_kind` ∈ `direct | delegated | unknown`；`inherited` 放在多对多关联表 `session_events` 中（同一事件在原会话为直接输入，在分叉会话为继承）。
  - `quoted_spans`（JSON 数组）标记人类消息内的粘贴片段区间，粘贴片段不可用于 `human_verbatim` 验证。
- **双层删除墓碑（`tombstones`）**：`target` ∈ `session | event | memory`，存 `key_hmac`（`HMAC(tombstone_hmac_key, native_or_composite_key)`）防止分叉会话或厂商 JSONL 回溯让已删内容复活。

### 2.3 L2 精炼记忆与双指针版本链（`memories`, `memory_versions`, `memory_reviews`, `memory_evidence`, `memory_refs`）
- **双版本指针**：
  - `head_version_id` + `head_state`（`proposed | active | dismissed`）：指向最新一次写入或提议。
  - `effective_version_id` + `effective_basis`（`human_approved | human_verbatim | policy_override`）：指向当前**可自动注入 `bootstrap`** 的生效版本。
  - 这样当 Agent 提交新的 `proposed` 修改时，不会把已获人类批准的 `effective` 版本挤出 `bootstrap`。
  - DB 级 CHECK 强制：`NOT (scope = 'global' AND effective_basis = 'human_verbatim')`，杜绝 `global` 记忆绕过人类审批自动升格。
- **外发限制继承**：`memories.origin_project_id` 记录记忆起源项目，即使 `scope = 'global'` 也能继承源项目的 `no_egress` 限制。
- **`topic_key` 唯一性（避开 SQLite NULL 陷阱）**：
  ```sql
  CREATE UNIQUE INDEX uq_memories_topic
  ON memories(scope, ifnull(project_id, ''), topic_key)
  WHERE topic_key IS NOT NULL AND archived_at IS NULL AND superseded_by IS NULL;
  ```
  未带 `expected_version` 撞上已有 `topic_key` 时返回 `topic_conflict` 与当前版本，不静默覆写。
- **不可变版本链与真双时间**：
  - `memory_versions.id` 使用全局唯一 UUIDv7（非自增整数，兼容多设备并发）；`base_version_id` 记录因果前置版本；`BEFORE UPDATE` 触发器强制版本表不可变。
  - `stance`（`affirmed | rejected`）把“被否决的技术方案”与审核状态 `dismissed` 彻底分离。
  - **真双时间**：`valid_from` / `valid_to`（左闭右开事实有效期，带 `valid_to > valid_from` 约束）与 `recorded_at`（系统获知时间，配合不可变版本链还原历史认知 `known_at`）。
  - `dedupe_hash`（`UNIQUE`）对 `(会话, scope, 项目, base_version_id, 规范化内容)` 去重，兜底模型重试换 `idempotency_key`。
- **证据与硬删除联动（`memory_evidence`）**：
  - `quote` 永不上云同步。
  - `evidence_stamp` 哈希覆盖 `(dedupe_key, content_hash, author_kind, quoted_spans)`；重解析后若原话与真人属性均未变则静默刷新指纹，否则 `human_verbatim` 立即撤销、`human_approved` 标待复核。
  - 触发器 `events_purge_evidence` 在删除 `events` 前自动把关联 `memory_evidence` 的 `quote`、`evidence_stamp`、`event_id` 全部置 `NULL` 并标为 `purged`；`pending`/`unmatched` 引用由应用层按会话清理。
- **精确关联过滤（`memory_refs`）**：`(version_id, kind, value)`，`kind` ∈ `tag | file | repo | command | symbol | url`。
- **索引追赶日志（`change_log`）**：与业务写入同事务递增 `seq`，驱动 `index.db` 异步幂等追赶。

---

## 3. `index.db` 结构与删除零残留

```sql
CREATE TABLE index_meta(
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;
-- 必存键：store_id, store_epoch, applied_seq, tokenizer_version, render_version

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
    UNIQUE(entity, entity_id, version_id, chunk_no)
) STRICT;

CREATE VIRTUAL TABLE docs_fts USING fts5(
    bi,
    uni,
    ident,
    tokenize = "unicode61 remove_diacritics 0 tokenchars '_-./:@#+$'"
);
INSERT INTO docs_fts(docs_fts, rank) VALUES('secure-delete', 1);
```

- **为何不用 `contentless_delete` FTS5**：实测 `contentless_delete` 即使开启 `secure-delete` 仍会在索引段残留旧词项；改用普通 FTS5 表 + `secure-delete = 1` + 连接级 `PRAGMA secure_delete = ON`，删除后索引段残留为 0。
- **重建判据**：打开 `index.db` 时核对 `store_id`、`store_epoch`、`tokenizer_version`、`render_version`；任一项不匹配或出现损坏，直接删除并从 `store.db` 重建。
