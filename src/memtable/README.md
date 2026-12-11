# memtable 组件

原子内存表组件, 基于纯 Safe Rust 并发无锁跳表承载活跃写入缓冲, 冻结只读视图与内存级范围墓碑索引.

## 1. 职责边界

- **做什么**:
  - 提供纯 Safe Rust 并发无锁有序 `MemTable`, 支持点写 (`Put`, `Delete`, `Merge`), 零堆分配点查 (`MemLookup`) 与双向迭代 (`MemTableIterator`);
  - 提供零拷贝冻结视图 `ImmutableMemTable`, 共享底层跳表并将内存 `RangeTombstone` 编译为 `FragmentedRangeTombstones`;
  - 精确追踪近似内存字节占用与序列号水位, 每次写入返回增量字节由上层联动 `WriteBufferManager`.
- **不做什么**:
  - 不直接写磁盘文件, 不反向依赖 `cache`, 不执行 `MergeOperator` 语义折叠, 不包含 `unsafe` 代码.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 内存表视图: `MemTable`, `ImmutableMemTable`, `MemBatchOp`, `MemLookup`, `MemTableStats`
- 迭代器: `MemTableIterator`

## 4. 关联决策与详细契约导航

- 关联决策: [多实例/CF ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [SuperVersion ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md), [并发写路径 ADR-0009](../../.agents/adr/0009-adaptive-write-thread-and-nonblocking-write-path.md), [内联键与合并刷盘 ADR-0016](../../.agents/adr/0016-pipelined-write-wal-wire-format-and-flush-merge.md).
- 并发内存表, 冻结与多版本点查规约: [specs/memtable-and-lookup.md](./specs/memtable-and-lookup.md) | 对应组件白盒: [specs/memtable-and-lookup-test.md](./specs/memtable-and-lookup-test.md)
- 双向内部迭代器规约: [specs/iterator.md](./specs/iterator.md) | 对应组件白盒: [specs/iterator-test.md](./specs/iterator-test.md)
