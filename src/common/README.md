# common 组件

基础公共组件, 为全仓提供类型化错误, 配置模型, 核心编码基元, 同步文件系统抽象, 原子指标快照与扩展回调契约.

## 1. 职责边界

- **做什么**:
  - 定义 `Error` 与 `Result` 类型化错误体系;
  - 定义 `DbOptions`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions` 与压缩级别配置 (仅承载纯配置参数及 `common` 内抽象, 不引入 `cache` 运行时句柄);
  - 定义 `InternalKey`, `SequenceNumber`, `ValueType`, `RangeTombstone`, `FragmentedRangeTombstones`, `Varint`, `CRC32C` 与 32 KiB `LogRecord` 物理帧编解码器;
  - 定义同步 `FileSystem` Trait (默认零开销 `PosixFs` 与测试可注入 `FaultFs`);
  - 定义无锁原子 `Statistics` 快照结构, `InternalIterator` 抽象以及 `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`, `MergeOperator` Trait.
- **不做什么**:
  - 不依赖任何上层存储组件 (`cache`, `wal`, `memtable`, `manifest`, `sstable`, `compaction`, `db`), 不维护全局可变静态状态, 不包含 `unsafe` 代码, 不绑定异步运行时或 OTel SDK.

## 2. 依赖关系

- **下游依赖**: 无 (底层基础组件).

## 3. 核心对外抽象

- 错误与配置: `Error`, `Result`, `DbOptions`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions`, `CompressionType`
- 键与帧基元: `InternalKey`, `SequenceNumber`, `ValueType`, `RangeTombstone`, `FragmentedRangeTombstones`, `LogSink`, `LogSource`, `LogFrameWriter`, `LogFrameReader`
- 系统与扩展: `FileSystem`, `PosixFs`, `FaultFs`, `Statistics`, `StatsSnapshot`, `InternalIterator`, `MergeOperator`, `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`

## 4. 关联决策与详细契约导航

- 关联决策: [分层 DAG ADR-0001](../../.agents/adr/0001-layered-dag-and-public-api.md), [WAL 帧格式 ADR-0003](../../.agents/adr/0003-wal-batch-framing-and-recovery.md), [写停顿背压 ADR-0007](../../.agents/adr/0007-compaction-merge-and-write-stall.md), [向量化写 ADR-0016](../../.agents/adr/0016-pipelined-write-wal-wire-format-and-flush-merge.md), [批量读原语 ADR-0019](../../.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md).
- 错误类型与配置规约: [specs/error-and-options.md](./specs/error-and-options.md) | 对应组件白盒: [specs/error-and-options-test.md](./specs/error-and-options-test.md)
- 键编码, 范围墓碑与 32 KiB 物理帧规约: [specs/encoding-and-keys.md](./specs/encoding-and-keys.md) | 对应组件白盒: [specs/encoding-and-keys-test.md](./specs/encoding-and-keys-test.md)
- 同步文件系统与故障注入抽象规约: [specs/filesystem.md](./specs/filesystem.md) | 对应组件白盒: [specs/filesystem-test.md](./specs/filesystem-test.md)
- 扩展回调, 内部迭代器与原子指标规约: [specs/extensions-and-stats.md](./specs/extensions-and-stats.md) | 对应组件白盒: [specs/extensions-and-stats-test.md](./specs/extensions-and-stats-test.md)
