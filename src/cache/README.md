# cache 组件

原子缓存与内存配额组件, 为多 `ColumnFamily` 与多 `DB` 实例提供防扫描污染的块缓存, 文件句柄缓存与写缓冲内存配额管理.

## 1. 职责边界

- **做什么**:
  - 提供分片并发, 分级防扫描污染的 `BlockCache` (32 或 64 分片, 实例级 `cache_namespace_id`, High-Pri Pool 优先驻留 Index/Filter/RangeDel 并支持 Pin 保护, Data Pool 采用 Midpoint Insertion 冷热双段 LRU);
  - 提供容量有界的 `TableCache`, 缓存已打开的 `SSTable` 文件句柄;
  - 提供 `WriteBufferManager`, 支持跨 `ColumnFamily` 或跨 `DB` 实例统计写缓冲内存占用并触发刷盘背压信号;
  - 支持通过 `Arc` 显式注入实现多实例共享或隔离.
- **不做什么**:
  - 不内置 `RowCache`, 不执行磁盘块格式解析或后台 Compaction 调度, 不维护全局静态缓存单例.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 缓存实体: `BlockCache`, `CacheKey`, `PinGuard`, `TableCache`, `WriteBufferManager`
- 统计与选项: `CacheStats`, `BlockPriority`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md).
- 组件契约状态: 契约文档 `src/cache/specs/` 与白盒测试待组件契约阶段补齐.
