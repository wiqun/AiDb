# 写入管线与四维 WriteStall 背压契约

定义纯 Safe Rust `WriteThread` Group Commit 写入管线, `WriteBatch` 跨列族原子提交与四维梯度 `WriteStall` 令牌桶/`Condvar` 背压机制.

## 1. 四维梯度 WriteStall 与平滑背压

```mermaid
flowchart TD
  Eval["评估 4 维压力信号"] --> Check{"存在 Stop 维度"}
  Check -->|是| NoSlow1{"no_slowdown"}
  NoSlow1 -->|是| Busy["递增统计并返回 Error::Busy"]
  NoSlow1 -->|否| Wait["Condvar 阻塞等待进度/BgError 唤醒"]
  Check -->|否| Delay{"存在 Delay 维度"}
  Delay -->|是| Pace["按 delayed_write_rate 令牌桶平滑限速"]
  Delay -->|否| Pass["直接放行写入"]
```

- **四维压力监控**:
  1. **MemTable 数量维度**: 当任一 CF 的 `imm_mems.len() >= max_write_buffer_number - 1` 时触发 `Stop` (`WriteStallKind::MemTable`).
  2. **WriteBufferManager 全局内存维度**: `WriteBufferManager::should_stall()` 为真时触发 `Stop` (`WriteStallKind::WriteBufferManager`).
  3. **L0 文件数维度**: 任一 CF `l0_count >= level0_stop_writes_trigger` 触发 `Stop`, `>= level0_slowdown_writes_trigger` 触发 `Delay` (`WriteStallKind::L0Files`).
  4. **Pending Compaction Bytes 维度**: `>= hard_pending_compaction_bytes_limit` 触发 `Stop`, `>= soft_pending_compaction_bytes_limit` 触发 `Delay` (`WriteStallKind::PendingCompactionBytes`), 该指标在安装 `SuperVersion` 时预计算缓存于 `SuperVersion` 内部供前台零分配读取.
- **无轮询平滑流控**:
  - `Stop` 阶段阻塞在 `Condvar` 上, 由 Flush 完成, Compaction 完成或 `BackgroundError` 设置时立即 `notify_all()` 唤醒;
  - `Delay` 阶段采用基于 `delayed_write_rate_bytes_per_sec` 的平滑令牌桶限速, 并更新 `write_stall_delayed_bytes`;
  - `WriteOptions::no_slowdown = true` 时遇到 `Delay` 或 `Stop` 立即递增 `write_stall_no_slowdown_rejects` 并返回 `Error::Busy`.

## 2. 纯 Safe Rust WriteThread Group Commit

- 写线程通过安全协作队列 (`Mutex<VecDeque<Arc<WriteSlot>>>`, 零 `unsafe` 指针) 加入当前批次, 基于 `AtomicU8` 无锁槽位状态机 (`QUEUED` / `LOCKED_WAITING` / `ELECTED_LEADER` / `PARALLEL_WORK` / `DONE_OK` / `DONE_ERR`) 与每槽位私有 `Condvar` 协调; 引入三阶段自适应等待 (纯用户态 `spin_loop` -> `!sync` 下基于 `yield_credit` 的自适应 `yield_now` -> `Condvar` 回退) 消除高频 `futex` 切换.
- 提供无竞争单写零 `WriteSlot` 分配直通路径 (`leader_active_hint`), 并通过 `WritePayload::{Single, Batch}` 消除单条写 (`put`/`delete`/`merge`/`delete_range`) 的 `Vec` 堆分配; 同时保留 `WriteThread::run_exclusive` 独占屏障, 供 `freeze_cf_data`, `flush_cf` 与 `ingest_external_file` 串行执行.
- **Leader 批合并执行流程**:
  1. 校验无 `BackgroundError` 并执行 `WriteStall` 准入;
  2. 队首成为 Leader, 排空队列中同组等待的 Follower (可选 `group_commit_batch_us` 微秒窗口合并更多批);
  3. 预校验批内所有目标 `ColumnFamily` 存在且未删除, 为整组操作分配连续单调 `SequenceNumber`;
  4. 若 `use_wal = true` 且组内存在非 `disable_wal` 请求, 流式调用 `WALManager::append_batch_iter` (零中间 `Vec<BatchOpRef>`) 写入, 并按组内最高 `sync` 要求执行一次 `sync_data`;
  5. 经 `default_cf.super_version.load()` 无锁获取 `active_mem` 并调用 `MemTable::apply_batch` (默认 CF 组满足 `slots.len() >= 2 && total_ops >= 16` 时经 `ParallelMemGroup` 与 `LeaderGuard::disarm()` 并行写入无锁跳表), 合并计入 `WriteBufferManager::reserve_mem`;
  6. `Release` 推进 `committed_sequence`, 触发达 `write_buffer_size` 或全局水位 `should_flush()` 的 CF 冻结切换新 `MemTable` (`freeze_cf_data` 透传 `sync_wal` 至 `rotate_wal_if_non_empty(sync_wal)` 剥离 `sync=false` 前台 `sync_all()`) 并发布新 `SuperVersion`, 最后完成并唤醒全部 Follower.
