# ADR-0003: 单写者 `memoryd` 与 `store.db` / `index.db` 双库分离

- **状态**：已采纳（2026-12-22）
- **背景**：采集、历史回溯、MCP 写入、FTS 索引、CLI 与未来 Tauri 若各自打开 SQLite 写连接，会产生锁竞争、长读事务阻塞 WAL checkpoint 及跨 `ATTACH` 事务不具崩溃原子性等风险。
- **决策**：
  1. `memoryd` 持有 `flock` 独占锁，成为唯一数据库写入者；所有客户端（含未来 Tauri）统一走本地 RPC。
  2. 拆分为 `store.db`（真相源，`WAL` + `synchronous=FULL` + `secure_delete=ON`）与 `index.db`（完全可删可重建的衍生索引库，普通 FTS5 + `secure-delete=1`，绝不上云）。
  3. 写入在 `store.db` 同事务落业务行、游标与 `change_log(seq)`；`index.db` 异步幂等追赶；所有召回结果返回前必回查 `store.db` 过滤墓碑与权限。
- **后果**：写路径短事务低竞争；索引升级/损坏可零风险整库重建；删除后不存在异步索引泄露。
