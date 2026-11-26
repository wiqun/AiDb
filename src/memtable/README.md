# memtable 组件

原子内存表组件, 基于纯 Safe Rust 并发无锁跳表承载活跃写入缓冲, 冻结只读视图与内存级范围墓碑索引.

## 1. 职责边界

- **做什么**:
  - 提供高并发无锁跳表 `MemTable`, 支持点写 (`Put`, `Delete`, `Merge`), 点查与范围双向迭代;
  - 提供冻结后的只读视图 `ImmutableMemTable`, 记录冻结水位供后台刷盘写出 `L0` `SSTable`;
  - 维护内存级 `RangeTombstone` 记录集合与片段化索引 (`FragmentedRangeTombstones`), 支撑点查与扫描期范围删除判定;
  - 精确追踪近似内存字节数, 联动上层 `WriteBufferManager` 与冻结阈值判断.
- **不做什么**:
  - 不直接写磁盘文件, 不做跨 `MemTable` 合并或 `MergeOperator` 语义折叠, 不包含 `unsafe` 代码.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 内存表视图: `MemTable`, `ImmutableMemTable`, `MemTableIterator`
- 范围墓碑与状态: `MemTableStats`, `PointLookupResult`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md).
- 组件契约状态: 契约文档 `src/memtable/specs/` 与白盒测试待组件契约阶段补齐.
