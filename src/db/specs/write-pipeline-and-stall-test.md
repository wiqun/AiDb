# 写入管线与四维 WriteStall 白盒测试计划

针对 [write-pipeline-and-stall.md](./write-pipeline-and-stall.md) 的四维背压信号, `Condvar` 唤醒, 平滑令牌桶与纯 Safe Rust `WriteThread` 建立白盒验证.

## 1. WriteStall 状态机测试

- `stall_evaluates_four_dimensions_and_priority`: 验证 4 维信号能准确区分 `None`, `Delay`, `Stop` 及对应的 `WriteStallKind`, 且 `Stop` 优先级高于 `Delay`.
- `stall_no_slowdown_returns_busy_immediately`: 验证 `no_slowdown = true` 遇 `Delay`/`Stop` 时不阻塞且立即返回 `Error::Busy` 并递增 `write_stall_no_slowdown_rejects`.
- `stall_stop_wakes_immediately_on_signal_or_bg_error`: 验证线程阻塞在 `Stop` 状态时, 调用 `notify_progress()` 或设置 `BackgroundError` 后立即被 `Condvar` 唤醒.
- `token_bucket_smoothly_paces_delayed_writes`: 验证 `Delay` 阶段扣减令牌并准确记录 `write_stall_delayed_bytes`.

## 2. WriteThread 与跨列族原子批测试

- `write_thread_groups_concurrent_writers_and_preserves_order`: 多线程并发提交写请求, 验证 Leader 批量合并执行并按序分配序列号, 全部 Follower 准确收到结果.
- `write_thread_propagates_leader_error_to_all_group_followers`: 验证 Leader 执行失败时同组 Follower 均收到错误且后续队列不卡死.
- `db_cross_cf_atomic_write_batch_and_isolation`: 验证跨多个 `ColumnFamily` 的 `WriteBatch` 原子可见性与各列族数据隔离.
- `db_concurrent_group_commit_write_thread`: 验证多并发写线程同时写入 `DB` 的数据完整性和并发安全.
- `write_thread_run_exclusive_never_skipped_under_concurrent_submits`: 多线程高并发提交写批期间穿插调用 `run_exclusive`, 验证独占回调永不被跳过且严格串行于写组之外执行.
- `write_thread_uncontended_and_parallel_dispatch`: 验证无竞争单写直通路径, `ParallelMemGroup` 多槽位并行派发与 `LeaderGuard::disarm()` 末位完成者交接领导权后队列持续可用.
