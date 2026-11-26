# common 组件

基础公共组件, 为全仓提供类型化错误, 配置模型, 核心编码基元, 同步文件系统抽象, 原子指标快照与扩展回调契约.

## 1. 职责边界

- **做什么**:
  - 定义 `Error` 与 `Result` 类型化错误体系;
  - 定义 `Options`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions` 与压缩级别配置;
  - 定义 `InternalKey`, `SequenceNumber`, `ValueType`, `RangeTombstone`, `FragmentedRangeTombstones`, `Varint`, `CRC32C` 与 32 KiB `LogRecord` 物理帧编解码器;
  - 定义同步 `FileSystem` Trait (默认零开销 `PosixFs` 与测试可注入 `FaultFs`);
  - 定义无锁原子 `Statistics` 快照结构, `InternalIterator` 抽象以及 `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`, `MergeOperator` Trait.
- **不做什么**:
  - 不依赖任何上层存储组件, 不维护全局可变静态状态, 不包含 `unsafe` 代码, 不绑定异步运行时或 OTel SDK.

## 2. 依赖关系

- **下游依赖**: 无 (底层基础组件).

## 3. 核心对外抽象

- 错误与配置: `Error`, `Result`, `Options`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions`, `CompressionType`
- 键与帧基元: `InternalKey`, `SequenceNumber`, `ValueType`, `RangeTombstone`, `FragmentedRangeTombstones`, `LogRecord`
- 系统与扩展: `FileSystem`, `PosixFs`, `FaultFs`, `Statistics`, `InternalIterator`, `MergeOperator`, `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-public-api.md), [ADR-0003](../../.agents/adr/0003-wal-batch-framing-and-recovery.md), [ADR-0007](../../.agents/adr/0007-compaction-merge-and-write-stall.md).
- 组件契约状态: 契约文档 `src/common/specs/` 与白盒测试待组件契约阶段补齐.
