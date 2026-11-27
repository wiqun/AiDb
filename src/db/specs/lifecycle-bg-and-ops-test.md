# 实例生命周期, 后台调度与运维操作白盒测试计划

针对 [lifecycle-bg-and-ops.md](./lifecycle-bg-and-ops.md) 的目录锁, WAL 崩溃恢复, `BackgroundError` 只读降级, 后台过滤与监听回调, 列族管理, `Checkpoint` 及 `ingest_external_file` 建立白盒验证.

## 1. 目录锁, 恢复与故障降级测试

- `db_exclusive_dir_lock_blocks_second_open_even_without_wal`: 验证同一目录在 `use_wal = false` 时同样被独占 `LOCK` 阻止二次打开, 首实例 `Drop` 后可正常重新打开.
- `db_wal_crash_recovery_and_tail_truncation_with_fault_fs`: 使用 `FaultFs` 模拟写入未刷盘崩溃与尾部损坏截断, 验证重启后准确恢复完整批记录并自愈尾部.
- `db_background_error_switches_to_readonly_degraded_mode`: 使用 `FaultFs` 在后台 Flush 注入写入错误, 验证 `DB` 进入 `BackgroundError` 只读降级态, 拒绝新写入但旧数据仍可读.

## 2. 后台 Compaction 回调与多实例隔离测试

- `db_compaction_filter_with_reader_and_post_install_removal_listener`: 触发真实后台 Compaction, 验证 `CompactionFilter::filter_with_reader` 生效且 `CompactionRemovalListener` 在 `SuperVersion` 安装后准确收到被移除最新 `Put` 键通知 (监听器内重入 `DB::get` 不死锁且可见最新视图).
- `db_multi_instance_shared_resources_and_isolation`: 验证同进程双 `DB` 实例在共享 `DBSharedResources` (`BlockCache`, `TableCache`, `WriteBufferManager`) 时数据完全隔离且共享配额正常运作.

## 3. 列族, Checkpoint 与外部 SST 导入测试

- `db_create_and_drop_column_family_and_reopen`: 验证动态创建与删除列族, 重启后 `list_column_families` 与存活列族数据准确恢复.
- `db_checkpoint_hardlink_independent_open`: 在持续写入后创建 `Checkpoint`, 再对原库执行写入与删除, 验证从 `Checkpoint` 目录独立打开的 `DB` 完整保留快照时刻数据.
- `db_ingest_external_file_zero_rewrite_with_global_seqno`: 使用 `SstFileWriter` 生成外部 SST 并调用 `ingest_external_file` 导入, 验证已有与新写入覆盖关系 (`global_seqno`) 及读取结果正确.

## 4. 缺陷回归测试

- `regression_bug_01_drop_during_background_flush_no_deadlock`: 后台 Flush 进行中并发 `drop(db)`, 验证在超时阈值内无 AB-BA 死锁正常退出.
- `regression_bug_02_compaction_filter_persists_after_reopen_single_and_multi_cf`: 单 CF 与多 CF 场景下 `CompactionFilter` 移除键并关闭重开, 验证 WAL 轮转与 `cf_flushed_seq` 水位双保险阻止已删键复活.
- `regression_bug_03_concurrent_flush_and_compact_preserves_order`: 多线程并发写 + `flush_cf` + `compact_range_cf`, 验证单 CF 最老优先串行 Flush 与 `flush_cv` 等待机制保证键值版本不乱序, 已删键不复活.
- `regression_open_db_advances_wal_number_past_crash_wal`: 模拟残留高编号 WAL 崩溃重启, 验证 `DB::open` 推进 `next_file_number` 不覆盖已有 WAL.
- `[Regression]` `regression_bug_04_iterator_pins_obsolete_sst_until_drop` (`src/db/regression_tests.rs`): 验证在途 `DBIterator` 钉住旧 `SuperVersion` 阻止 `gc_obsolete_files` 提前删文件并在 `Drop` 时补扫回收.
- `[Regression]` `regression_bug_04_guard_and_drop_cf_pin_obsolete_sst` (`src/db/regression_tests.rs`): 验证 `FileDeletionGuard` 与 `drop_column_family` 下的延迟文件清理正确性.
