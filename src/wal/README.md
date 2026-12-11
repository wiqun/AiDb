# wal 组件

原子预写日志组件, 负责 Batch 级逻辑日志编解码, 顺序持久化, 流式崩溃恢复与多 `ColumnFamily` 日志回收.

## 1. 职责边界

- **做什么**:
  - 复用 `common` 的 `32 KiB` CRC32C 物理帧编解码器, 将单个 `WriteBatch` 或 `WriteGroup` 编码为单条 `BatchRecord` (`first_seq`, `op_count`, 多 CF `op_tag`/`cf_id`/`varint32` 键值);
  - 管理 WAL 文件顺序写入, 空间预分配, 优雅轮转截断与按需 `fsync`;
  - 提供 `WalRecoveryIter` 流式崩溃恢复迭代器, 仅允许在最后一个 WAL 文件物理尾部截断自愈, 非末文件截断或中间损坏块硬报 `Error::Corruption`;
  - 基于 `min_log_number` 水位执行安全 WAL 回收, 并配合 `max_total_wal_size` 输出冷 CF 强制刷盘信号.
- **不做什么**:
  - 不持有数据目录独占 `LOCK` (由 `db` 直接持有), 不私自分配全局文件编号, 不执行全量内存物化恢复.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 逻辑载荷: `BatchOpTag`, `BatchOp`, `BatchOpRef`, `BatchRecord`, `encode_batch_refs`, `encode_batch_header`, `encode_op_into`, `encode_op_bytes_mut`
- 管理与恢复: `WALManager`, `WalConfig`, `WalFileMeta`, `AppendOutcome`, `WalMetricsHandle`, `WalRecoveryIter`, `RecoveredBatch`, `RecoveryReport`

## 4. 关联决策与详细契约导航

- 关联决策: [多实例/CF ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [WAL 帧恢复 ADR-0003](../../.agents/adr/0003-wal-batch-framing-and-recovery.md), [并发写路径 ADR-0009](../../.agents/adr/0009-adaptive-write-thread-and-nonblocking-write-path.md), [预编码向量化 ADR-0016](../../.agents/adr/0016-pipelined-write-wal-wire-format-and-flush-merge.md).
- 批级逻辑载荷与编码格式规约: [specs/format-and-batch.md](./specs/format-and-batch.md) | 对应组件白盒: [specs/format-and-batch-test.md](./specs/format-and-batch-test.md)
- 日志管理, 轮转回收与流式崩溃恢复规约: [specs/manager-and-recovery.md](./specs/manager-and-recovery.md) | 对应组件白盒: [specs/manager-and-recovery-test.md](./specs/manager-and-recovery-test.md)
