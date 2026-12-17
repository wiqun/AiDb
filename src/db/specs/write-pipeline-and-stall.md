# db: 写入管线与四维 WriteStall 背压规约

定义纯 Safe Rust `WriteThread` Group Commit 写入管线, `WriteBatch` 跨列族原子提交与四维梯度 `WriteStall` 令牌桶/条件等待阻塞背压机制. 对应测试见 [write-pipeline-and-stall-test.md](./write-pipeline-and-stall-test.md).

## 1. 四维梯度 WriteStall 与平滑背压

```mermaid
flowchart TD
  Eval["评估 4 维压力信号"] --> Check{"存在 Stop 维度"}
  Check -->|是| NoSlow1{"no_slowdown"}
  NoSlow1 -->|是| Busy["递增统计并返回 Error::Busy"]
  NoSlow1 -->|否| Wait["条件等待阻塞进度/BgError 唤醒"]
  Check -->|否| Delay{"存在 Delay 维度"}
  Delay -->|是| Pace["按 delayed_write_rate 令牌桶平滑限速"]
  Delay -->|否| Pass["直接放行写入"]
```

- **四维压力监控与原子快路径**:
  1. **MemTable 数量维度**: 当任一 CF 的不可变 `MemTable` 数量达到 `max_write_buffer_number - 1` 时触发 `Stop` (`WriteStallKind::MemTable`).
  2. **WriteBufferManager 全局内存维度**: `WriteBufferManager::should_stall()` 为真时触发 `Stop` (`WriteStallKind::WriteBufferManager`).
  3. **L0 文件数维度**: 任一 CF `l0_count >= level0_stop_writes_trigger` 触发 `Stop`, `>= level0_slowdown_writes_trigger` 触发 `Delay` (`WriteStallKind::L0Files`).
  4. **Pending Compaction Bytes 维度**: `>= hard_pending_compaction_bytes_limit` 触发 `Stop`, `>= soft_pending_compaction_bytes_limit` 触发 `Delay` (`WriteStallKind::PendingCompactionBytes`), 该指标在安装 `SuperVersion` 时预计算缓存于 `SuperVersion` 内部, 并由冻结/Flush/Compaction/Ingest/卸载等变更点原子刷新 `stall_fast_ok` 标志供无背压热路径零 `SuperVersion` 加载直通.
  - **多 CF 严厉度取最大**: 多 `ColumnFamily` 下按最严格维度 (`Stop > Delay > None`) 聚合全局 `StallDecision`, 宽松 CF 不得掩盖严格 CF 的 `Stop` 或 `Delay`.
- **无轮询平滑流控**:
  - `Stop` 阶段进入条件等待阻塞, 由 Flush 完成, Compaction 完成或 `BackgroundError` 设置时立即统一唤醒;
  - `Delay` 阶段采用基于 `delayed_write_rate_bytes_per_sec` 的平滑令牌桶限速, 并更新 `write_stall_delayed_bytes`;
  - `WriteOptions::no_slowdown = true` 时遇到 `Delay` 或 `Stop` 立即递增 `write_stall_no_slowdown_rejects` 并返回 `Error::Busy`.

## 2. WritePipeline 门面与两级流水线 WriteThread

- **分层深化边界**: `WritePipeline` (`src/db/write_pipeline.rs`) 私有持有 `WriteThread`, `WriteStallController`, `stall_fast_ok` 与 `freeze_needed`, 并私有持有线程局部 `WRITE_SLOT_CACHE` 与空闲冻结闭环; 底层通用 `WriteThread` (`src/db/write_thread.rs`) 与自适应等待器 `SlotWaiter` (`src/db/write_waiter.rs`) 通过泛型静态分发窄 Trait `WriteGroupHandler` 与上层解耦, 并在 `Serial` 路径或独占屏障前**按构造自动排空 Stage 2** (`wait_mem_stage_idle`), 消除跨文件时序手工约定.
- 写线程通过安全协作批合并队列 (零 `unsafe` 指针) 加入当前批次, 基于无锁原子槽位状态机与每槽位私有等待器协调; 引入三阶段自适应等待 (纯用户态自旋 -> `!sync` 下基于让出信用的自适应让出 -> 阻塞睡眠回退) 消除高频 `futex` 切换.
- 提供两条行为等价路径: (1) 无竞争单写直通路径, 单条默认 CF `Put` 合并为单次连续缓冲分配或线程局部 `VALUE_SLAB` 预编码 (`WriteBatch` 直接按 `BatchRecord` 线格式预编码并经 `checked_u32_len` 严格校验), 零 `WriteSlot` 与 `Vec` 分配; (2) 统一组提交骨架 (`prepare_group` -> `apply_serial` / `apply_parallel_slot` + `finalize_parallel`); 线程局部 `WRITE_SLOT_CACHE` 槽位提交后即时清理/分离 `payload` 防止大载荷驻留, 末位并行完成者在**先**更新 Stage 2 活跃标记 (`mem_active_hint` / 后继组移交) **后**再唤醒同组槽位.
- **两阶段流水线写入与 Leader 批合并执行流程**:
  1. `WritePipeline::submit` 校验无 `BackgroundError` 并执行 `WriteStall` 准入;
  2. 队首成为 Leader, 排空队列中同组等待的 Follower (可选 `group_commit_batch_us` 微秒窗口合并更多批);
  3. `prepare_group` 预校验批内所有目标 `ColumnFamily` 存在且未删除, 为整组操作分配连续单调 `SequenceNumber`, 并精确按各操作键值净长度累加 `logical_write_bytes` (不混入 WAL 物理帧头字节);
  4. 在写 `WAL` 前检查并预冻结已超 `write_buffer_size` 的目标活跃 `MemTable` (必要时通过 `Stage1Context::drain_mem_stage` 排空 Stage 2), 保证组内全部操作落盘后可原子写入统一目标内存表集合;
  5. 若 `use_wal = true` 且组内存在非 `disable_wal` 请求, 调用 `WALManager::append_preencoded_slices` (前置 12B `BatchRecord` 头并经 `write_all_vectored` 一次提交预编码切片) 写入, 并按组内最高 `sync` 要求执行一次 `sync_data`;
     - **约束**: `WAL` 追加后若 `WAL` 总量超过 `max_total_wal_size` 而冻结了当前活跃 `MemTable`, 组内应用前必须重新读取最新 `SuperVersion` 的活跃 `MemTable`, 不得沿用写 `WAL` 之前抓取的旧表, 否则返回 `MemTable is frozen`.
  6. 当组内槽位 `>= 2` 且总操作 `>= 16` (`PARALLEL_MEMTABLE_MIN_OPS = 16`) 且无部分列族错误时派发 Stage 2 并行写入, 否则由 `WriteThread` 自动排空 Stage 2 后进入 `apply_serial` 写入活跃 `MemTable`; 多 `ColumnFamily` 单批路径与 `Serial` 路径均直接复用 WAL 写后刷新的活跃 `MemTable` 句柄集合流式写入, 消除二次列族表加锁与操作切片 `Vec` 中转分配, 并合并计入 `WriteBufferManager::reserve_mem`;
  7. `Release` 推进 `committed_sequence`, 触发达 `write_buffer_size` 或全局水位 `should_flush()` 的 CF 冻结切换新 `MemTable` (`sync=false` 前台冻结轮转 `WAL` 剥离 `sync_all()`), 发布新 `SuperVersion`, 并在退出前按 `freeze_needed` 执行空闲冻结检查.
