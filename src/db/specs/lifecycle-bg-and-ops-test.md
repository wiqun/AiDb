# db: 实例生命周期, 后台调度与运维操作 测试说明

本文件对应 [lifecycle-bg-and-ops.md](./lifecycle-bg-and-ops.md), 说明目录独占锁, WAL 崩溃恢复, `BackgroundError` 只读降级, 后台回调, 列族管理, `Checkpoint`, `ingest_external_file` 及历史缺陷回归的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/db/tests.rs`, `src/db/ops_tests.rs`, `src/db/regression_tests.rs`, `src/db/multicf_regression_tests.rs`, `src/db/file_lifecycle.rs` 及 `src/db/checkpoint_ingest.rs`.
- **按需执行命令**:

```sh
cargo test db::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 目录独占 `LOCK` (`use_wal = false` 同样生效)` | 打开首个 `DB` (`use_wal = false`) 后尝试同进程二次打开同一目录, 再 `Drop` 重开 | 二次打开立即被 `LOCK` 拒绝; 首实例 `Drop` 释放锁后可正常重新打开 |
| `[W] `FaultFs` WAL 崩溃恢复与尾部自愈` | 模拟写入未刷盘崩溃与 WAL 末尾半写损坏截断后重新打开 `DB` | 完整批记录准确恢复, 末尾残帧自动截断自愈 |
| `[W] `BackgroundError` 只读降级` | 通过 `FaultFs` 在后台 Flush 注入写入错误后继续提交前后台读写 | `DB` 锁定首个后台错误进入只读降级态, 拒绝新写入并返回 `Error::BackgroundError`, 旧数据仍可读 |
| `[W] 后台 `filter_with_reader` 与后置移除回调` | 触发真实后台 Compaction 并配置 `CompactionFilter::filter_with_reader` 与 `CompactionRemovalListener` | 过滤生效且监听器在 `SuperVersion` 安装后收到通知 (回调内重入 `DB::get` 不死锁且可见最新视图) |
| `[W] 多实例 `DBSharedResources` 隔离与共享配额` | 同进程创建两个共享 `BlockCache`, `TableCache`, `WriteBufferManager` 的 `DB` 实例 | 两实例键空间与数据完全隔离, 共享配额统计与背压正常联动 |
| `[W] 动态列族管理, `Checkpoint` 与外部 SST 导入` | 动态创建/删除 CF 重启, 持续写入后创建 `Checkpoint`, 使用 `SstFileWriter` 导入外部 SST | 列族恢复准确; `Checkpoint` 独立打开保留快照数据; 导入 SST 的 `global_seqno` 覆盖顺序正确 |
| `[W] 后台 Flush 期间 `Drop` 死锁` `[Regression]` | 后台 Flush 进行中并发执行 `drop(db)` | 在超时阈值内无 AB-BA 死锁正常退出 |
| `[W] 过滤删除键重启复活` `[Regression]` | 单 CF 与多 CF 场景下 `CompactionFilter` 移除键后关闭重开 | WAL 轮转与已刷盘序列号水位双保险阻止已删键复活 |
| `[W] 并发 Flush 与压实乱序及输出区间互斥` `[Regression]` | 多线程并发写 + `flush_cf` + `compact_range_cf`, 以及同输出层重叠区间抢占测试 | 锁内挑选手动压实与 `L1+` 输出区间互斥阻止并发 `TrivialMove` 引发 `L1` 重叠与键乱序 |
| `[W] 崩溃残留高编号 WAL 文件号回卷` `[Regression]` | 目录存在高编号残留 WAL 时执行 `DB::open` 并继续写入轮转 | 启动阶段推进 `next_file_number` 越过历史最大 WAL 编号, 不覆盖旧文件 |
| `[W] 在途读视图与保护窗口延迟回收` `[Regression]` | 持有 `DBIterator` 或文件删除保护窗口期间触发 Compaction / `drop_column_family` | 引用释放前旧 SST 不被提前删除, 释放后完成补扫回收 |
| `[W] `CompactionRemovalListener` 长键透传不截断` `[Regression]` | 写入 `7B`, `8B` 与 `17B` 被过滤移除的键并执行压实 | 回调列表精确保留完整原始 `UserKey`, 无 8B 误截断 |
| `[W] `CompactionPointReader::get_cf` 跨 CF 点查与已删 CF 拦截` | 在 `subkey` CF 挂载过滤器跨 CF 点查 `default` CF 并探测已删 CF | 准确按跨 CF 元键保留/移除子键, 已删 CF 返回 `ColumnFamilyDropped`, 前台 `Get` 统计不变 |
| `[W] `DB::sync_wal` 轮转补刷, 故障传播与禁用 WAL` | 非同步写入触发 WAL 轮转后注入 `FailOnSync` 并恢复重开, 同时测试 `use_wal = false` | 故障时显式报错, 恢复后 `sync_wal()` 刷盘成功且重启全量恢复, `use_wal = false` 返回 `Ok(())` |
| `[W] 跨旋转切分边界 `RangeTombstone` 压实与边界点查` `[Regression]` | 小 `target_file_size_base` 下写入跨切分边界 `delete_range` 与边界新写并压实至 `L1` | `L1` 各 SST 键范围不重叠, 全部未删键 (含切分边界键) 点查准确, 被删键返回 `None` |
| `[W] 多 CF 空冷列族不钉死旧 WAL` `[Regression]` | 创建 3 个 CF 并仅对 `default` 持续写入触发多轮 WAL 轮转与 Flush | 其余空列族 `log_number` 随 Flush 推进至活跃 WAL, 历史 `wal_*.log` 自动回收仅保留当前活跃文件 |
| `[W] `delete_files_in_range_cf` 区间卸载与安全边界` | 构造 `L0`/`L1` 含完全落入, 半开上界 `== end`, 跨边界, 含 `RangeTombstone` 文件及活跃 `DBIterator` | 仅卸载 `L1+` 完全落入且无 `RangeTombstone` 文件; 活跃迭代器可读完, Drop 后物理删盘; `begin >= end` 返回 `0`, 已删 CF 报错 |
| `[W] `DB::storage_metrics` 只读 LSM 运行态快照` | 打开多 CF 实例写入数据, 持有并释放 `Snapshot`, 依次执行 `flush` 与 `compact_range` 后采样 `storage_metrics()`, 并验证小 `max_wal_size` 写入/刷盘及 `use_wal = false` | 准确反映各 CF `active_memtable_bytes`, `estimate_num_keys`, `levels[0].file_count`, `num_snapshots` 增减, `flush_count` 与 `compaction_count` 递增, 且 `total_wal_bytes`/`wal_file_count` 与磁盘一致 |
| `[W] `FileDeletionGuard` 释放补扫与启动清理 `< min_log` 过期 WAL` `[Regression]` | 1) 保护窗口内触发 Flush 后释放 `FileDeletionGuard`; 2) 注入 `< min_log` 孤儿 WAL 后重开 `DB` | 保护窗口释放立即回收过期 `WAL`; 启动打开立即清理 `< min_log` 孤儿 `WAL` |
| `[W] 多列族刷盘屏障与持久化水位读取` | `use_wal = false` 下向 `default` 与 `aux` 两列族写入后调用 `flush_cfs`, 断言 `flushed_sequence_cf`/`durable_sequence`, 再追加写入并 `flush_all_cfs` 后重开 | 屏障前两列族 `flushed_seq == 0`; 屏障后均推进且数据全部落盘重开可见; `flush_all_cfs` 覆盖全部列族且 `durable_sequence` 不低于各列族水位 |
