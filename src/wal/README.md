# wal 组件

原子预写日志组件, 负责 Batch 级逻辑日志编解码, 顺序持久化, 流式崩溃恢复与多 `ColumnFamily` 日志回收.

## 1. 职责边界

- **做什么**:
  - 复用 `common` 的 32 KiB CRC32C 物理帧编解码器, 将单个 `WriteBatch` 或 `WriteGroup` 编码为单条 `BatchRecord` (`first_seq`, `op_count`, 多 CF `op_tag`/`cf_id`/`varint32` 键值);
  - 管理 WAL 文件顺序写入, 空间预分配, 自动轮转 (`max_wal_size`) 与按需 `fsync`;
  - 提供流式崩溃恢复迭代器, 仅允许在最后一个 WAL 文件物理尾部截断自愈未写完分片或预分配零尾, 中间任意损坏块硬报错 `Error::Corruption`;
  - 基于活跃 CF 的 `min_log_number` 水位执行安全 WAL 回收, 并配合 `max_total_wal_size` 触发冷 CF 强制刷盘信号.
- **不做什么**:
  - 不持有数据目录独占 `LOCK` (由 `db` 直接持有), 不解析 `MemTable` 跳表结构或执行全量内存物化恢复.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 写入与管理: `WALManager`, `WalWriter`, `WalRecoveryIter`
- 载荷模型: `BatchRecord`, `BatchOp`, `WalFileMeta`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [ADR-0003](../../.agents/adr/0003-wal-batch-framing-and-recovery.md).
- 组件契约状态: 契约文档 `src/wal/specs/` 与白盒测试待组件契约阶段补齐.
