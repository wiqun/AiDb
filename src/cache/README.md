# cache 组件

原子缓存与内存配额组件, 为多 `ColumnFamily` 与多 `DB` 实例提供防扫描污染的块缓存, 文件句柄缓存与写缓冲内存配额管理.

## 1. 职责边界

- **做什么**:
  - 提供分片并发, 分级防扫描污染的 `BlockCache` (64 分片, 实例级 `namespace_id`, High-Pri Pool 优先驻留 Index/Filter/RangeTombstone 并支持 `PinGuard` 保护, Data Pool 采用 Midpoint Insertion 冷热双段真实 O(1) LRU);
  - 提供锁外打开, 容量有界的 `TableCache`, 缓存 `Arc<dyn RandomAccessFile>` 句柄;
  - 提供全无锁双水位 `WriteBufferManager`, 支持跨 `ColumnFamily` 或跨 `DB` 实例统计写缓冲内存占用并触发刷盘与写停顿背压信号;
  - 支持通过 `Arc` 显式注入实现多实例共享或隔离.
- **不做什么**:
  - 不内置 `RowCache`, 不执行磁盘块格式解析或后台 Compaction 调度, 不维护全局静态缓存单例.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 块缓存: `BlockCache`, `BlockCacheConfig`, `BlockPriority`, `CacheKey`, `PinGuard`, `CacheStats`
- 句柄与配额: `TableCache`, `TableCacheKey`, `WriteBufferManager`

## 4. 关联决策与详细契约导航

- 关联决策: [多实例/CF ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [SuperVersion ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md), [解析缓存 ADR-0010](../../.agents/adr/0010-prefix-bloom-parsed-cache-and-lockfree-read.md), [读零拷贝 ADR-0017](../../.agents/adr/0017-direct-superversion-readers-and-zero-copy-iter.md).
- 分级防扫描污染块缓存规约: [specs/block-cache.md](./specs/block-cache.md) | 对应组件白盒: [specs/block-cache-test.md](./specs/block-cache-test.md)
- 文件句柄缓存与写缓冲配额管理规约: [specs/table-and-write-buffer.md](./specs/table-and-write-buffer.md) | 对应组件白盒: [specs/table-and-write-buffer-test.md](./specs/table-and-write-buffer-test.md)
