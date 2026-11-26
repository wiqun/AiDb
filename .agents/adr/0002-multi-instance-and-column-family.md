---
status: Accepted
date: 2026-11-26
components: [common, cache, wal, memtable, manifest, db]
related: [0001-layered-dag-and-public-api]
supersedes:
superseded_by:
reason:
---

# ADR-0002: 多实例资源隔离与 ColumnFamily 共享 WAL 模型

## 1. 问题与背景

上层业务负载同时包含点查热点数据, 高频覆盖写对象, 大范围时序索引, 集合 Subkey 以及上层共识日志与状态机元数据. 历史 `aidb-origin` 仅支持单键空间 `DB`, 迫使上层将不同负载的数据通过键前缀混放在同一 `MemTable` 与 `Level` 中, 导致无法按负载特征差异化配置 `BlockCache`, 压缩算法, `MemTable` 大小与 `CompactionFilter`; 同时旧版存在进程级全局静态表 ID 映射, 妨碍同进程多 `DB` 实例完全隔离.

## 2. 最终决策

采用 **RocksDB 式共享 WAL 多 `ColumnFamily` 模型** 与 **显式依赖注入式多实例隔离**:

1. **单 `DB` 内多 `ColumnFamily` 共享与隔离边界**:
   - **共享部分**: 单 `DB` 共享 1 条 `WAL` 写入流, 1 套全局单调 `SequenceNumber` 空间与 1 份 `Manifest`, 从而原生保证**跨 `ColumnFamily` 的原子 `WriteBatch`** 与**跨 `ColumnFamily` 一致性 `Snapshot`**.
   - **隔离部分**: 每个 `ColumnFamily` 拥有独立的 `MemTable` / `ImmutableMemTable` 链, `Level` 文件集合 (`Version`), `SuperVersion`, `ColumnFamilyOptions` (含独立压缩算法, 写缓冲阈值, 压实策略) 以及独立的 `CompactionFilter` / `MergeOperator`.
2. **`ColumnFamily` 生命周期与默认列族**:
   - 每个 `DB` 内置默认 CF `"default"` (`cf_id = 0`), 不可删除;
   - 提供 `DB::open(path, opts)` 快捷打开单默认 CF, 以及 `DB::open_cf(path, opts, cf_descriptors)` 显式打开全部未删除 CF; 支持运行时 `create_column_family` 与 `drop_column_family`;
   - `drop_column_family` 先在 `Manifest` 持久化删除标记并拒绝新读写, 物理 SST 文件清理延迟至所有在途 `SuperVersion`, `Snapshot` 与 `DBIterator` 释放后执行.
3. **多实例资源注入与目录锁归属**:
   - `BlockCache`, `TableCache`, `WriteBufferManager` 与后台 Flush/Compaction 线程池均通过 `Arc` 显式注入 `Options`, 支持在同进程多 `DB` 或多 CF 间按需「完全隔离」或「共享配额」;
   - 数据目录独占 `LOCK` 由 `db` 经 `common::FileSystem` 直接持有, 不再耦合于 `wal`, 确保即便设置 `use_wal = false` 也严格阻止多进程并发打开同一目录.

## 3. 否决的备选方案

- **备选方案 A: 延续单键空间 `DB` + 上层键前缀模拟分区**:
  - **放弃原因**: 无法隔离 `MemTable` 刷盘频率与 `CompactionFilter`, 且前导前缀增加每个 Key 的存储开销与比较成本.
- **备选方案 B: 每个 `ColumnFamily` 拥有独立 `WAL` 与独立 `SequenceNumber`**:
  - **放弃原因**: 物理上无法实现跨 CF 原子 `WriteBatch` 与跨 CF 一致性快照 (若上层将 `metadata` 与 `subkey` 拆至不同 CF 将面临崩溃不一致风险).
- **备选方案 C: 使用进程级全局静态单例缓存或线程池**:
  - **放弃原因**: 违反多实例隔离红线, 导致同进程测试与多租户实例互相干扰指标与内存预算.

## 4. 影响与妥协代价

- **获得收益**: 兼得跨 CF 原子事务/一致快照能力与按负载隔离内存/压实/压缩策略的灵活性; 目录 `LOCK` 与 `wal` 解耦使 `use_wal = false` 场景同样安全.
- **妥协与限制**: 共享 `WAL` 意味着单一冷 CF 长期不刷盘会钉住旧 `WAL` 文件阻碍回收, 因此必须配套 `max_total_wal_size` 自动触发冷 CF Flush 的补偿机制 (见 [ADR-0003](./0003-wal-batch-framing-and-recovery.md)); 同时 `DB::open_cf` 要求调用方声明当前全部存活 CF.
