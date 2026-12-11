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

## 2. 纯 Safe Rust WriteThread Group Commit

- 写线程通过安全协作批合并队列 (零 `unsafe` 指针) 加入当前批次, 基于无锁原子槽位状态机与每槽位私有等待器协调; 引入三阶段自适应等待 (纯用户态自旋 -> `!sync` 下基于让出信用的自适应让出 -> 阻塞睡眠回退) 消除高频 `futex` 切换.
- 提供无竞争单写零槽位分配直通路径, 单条 `Put` 合并为单次连续缓冲分配或线程局部 `VALUE_SLAB` 预编码, `WriteBatch` 内部采用紧凑连续缓冲直接按 `BatchRecord` 线格式预编码 (`checked_u32_len` 严格校验长度上界); 线程局部 `WRITE_SLOT_CACHE` 槽位提交后即时清理/分离 `payload` 防止大载荷驻留. 同时保留写入管线独占屏障, 供列族冻结, 手动 Flush 与 `ingest_external_file` 串行执行.
- **两阶段流水线写入与 Leader 批合并执行流程**:
  1. 校验无 `BackgroundError` 并执行 `WriteStall` 准入;
  2. 队首成为 Leader, 排空队列中同组等待的 Follower (可选 `group_commit_batch_us` 微秒窗口合并更多批);
  3. 预校验批内所有目标 `ColumnFamily` 存在且未删除, 为整组操作分配连续单调 `SequenceNumber`, 并精确按各操作键值净长度累加 `logical_write_bytes` (不混入 WAL 物理帧头字节);
  4. 在写 `WAL` 前检查并预冻结已超 `write_buffer_size` 的目标活跃 `MemTable`, 保证组内全部操作落盘后可原子写入统一目标内存表集合;
  5. 若 `use_wal = true` 且组内存在非 `disable_wal` 请求, 调用 `WALManager::append_preencoded_slices` (前置 12B `BatchRecord` 头并经 `write_all_vectored` 一次提交预编码切片) 写入, 并按组内最高 `sync` 要求执行一次 `sync_data`;
  6. 无锁加载目标 CF 的活跃 `MemTable` 并应用批操作 (多 CF 并发写组满足并行阈值 `PARALLEL_MEMTABLE_MIN_OPS = 16` 时采用两阶段流水线派发并预先全量校验 CF 句柄防止部分写入), 合并计入 `WriteBufferManager::reserve_mem`;
  7. `Release` 推进 `committed_sequence`, 触发达 `write_buffer_size` 或全局水位 `should_flush()` 的 CF 冻结切换新 `MemTable` (`sync=false` 前台冻结轮转 `WAL` 剥离 `sync_all()`) 并发布新 `SuperVersion`, 最后完成并唤醒全部 Follower.
