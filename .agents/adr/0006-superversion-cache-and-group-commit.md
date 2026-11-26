---
status: Accepted
date: 2026-11-26
components: [cache, memtable, db]
related: [0001-layered-dag-and-public-api, 0002-multi-instance-and-column-family, 0003-wal-batch-framing-and-recovery]
supersedes:
superseded_by:
reason:
---

# ADR-0006: SuperVersion 无锁读视图, 分级防污染 BlockCache 与 Safe WriteThread

## 1. 问题与背景

`aidb-origin` 在并发控制与缓存层存在四项深层隐患:
1. 读路径拆分持有 5 把 `RwLock` (`memtable`, `immutable_memtables`, `sstables`, `sst_range_tombstones`, `version_set`), 且 `get()` 取已分配 `sequence` 而 `scan()`/`snapshot()` 取 `committed_sequence`, 存在视图撕裂与读未提交数据的风险;
2. `WriteThread` 依赖裸指针 `*mut Writer` 与 `unsafe impl Send/Sync`, 违反全仓 Safe Rust 红线;
3. 单池 LRU `BlockCache` 极易被上层大范围扫描 (`ZRANGEBYSCORE` 等) 与 `1.5 MiB` 状态表大块读取冲刷, 挤出热点索引与点查块;
4. `RowCache` 在多 CF, `DeleteRange`, `MergeOperator` 与 `Snapshot` 语义下难以做到 O(1) 精准失效, 分散宝贵内存预算; 后台线程依赖固定 `500 ms` 轮询导致唤醒延迟.

## 2. 最终决策

1. **每 CF `SuperVersion` 无锁读视图与统一 MVCC 可见性**:
   - 每个 CF 通过 `arc-swap` 原子发布不可变 `Arc<SuperVersion>`, 聚合当前 `active MemTable`, `immutable MemTables`, `Arc<Version>` 及对应的 `FragmentedRangeTombstones` 视图与 `sv_number`;
   - 全部读入口 (`get`, `get_pinned`, `multi_get`, `key_exists`, `DBIterator`, `Snapshot`) **零大锁**: 一次原子 load 获取 `SuperVersion` 守卫并统一以 `committed_sequence.load(Acquire)` 为可见上界; 仅在释放/替换旧 `SuperVersion` 时延迟回收不再被引用的 `MemTable` 与 SST.
2. **统一分级防扫描污染 `BlockCache`, 彻底移除 `RowCache`**:
   - 移除 `RowCache`, 将全部缓存内存集中于 32 或 64 分片并发 `BlockCache`, 使用实例内分配的 `(cache_namespace_id, file_number, block_offset)` 作为键;
   - 每个分片按 `high_pri_pool_ratio` (默认 `0.25`) 划分为 **High-Pri Pool** (Index / Filter / RangeDel 块优先准入并支持 `PinGuard` 保护) 与 **Data Pool** (采用 Midpoint Insertion 冷热双段 LRU: 新块进冷段头部, 二次命中才晋升热段, 一次扫描块在冷段快速驱逐而不冲刷热块);
   - 支持 `ReadOptions::fill_cache = false` (Compaction 读默认不填缓存).
3. **纯 Safe Rust `WriteThread` Group Commit 写入管线**:
   - 写线程通过安全协作队列 (`Mutex<VecDeque<Arc<WriteSlot>>>` + `Condvar`, 零裸指针) 加入 `WriteGroup`;
   - 队首 Leader 排空当前队列 (支持可选微秒级 `group_commit_batch_us` 合并窗口): 批量分配连续 `SequenceNumber` -> 合并编码 Batch 级 WAL Record 并按组内最高同步要求执行一次 `fsync` -> 写入无锁跳表 `MemTable` (小批由 Leader 直接顺序写入减少线程切换开销, 超过阈值批规模时并行唤醒 Follower 共写跳表) -> Release 推进 `committed_sequence` 并唤醒所有 Follower -> 达阈值切分新 `MemTable` 并更新 `SuperVersion`.
4. **事件驱动后台线程池与 `BackgroundError` 降级**:
   - 独立的 Flush 线程池与 Compaction 线程池 (支持按实例配置或共享注入) 全程事件驱动 (`Condvar` / 有界通道), 废除固定轮询;
   - 后台遭遇不可恢复 I/O 或损坏错误时, `DB` 立即转入 `BackgroundError` 只读故障态, 锁定首个错误并拒绝后续全部前台写入, 已有数据仍可安全只读.

## 3. 否决的备选方案

- **备选方案 A: 保留多把 `RwLock` 拆锁与裸指针 `WriteThread`**:
  - **放弃原因**: 无法从根本上消除跨锁视图撕裂, 且违反 `#![forbid(unsafe_code)]` 红线.
- **备选方案 B: 保留默认关闭的可选 `RowCache`**:
  - **放弃原因**: `DeleteRange` 与 `MergeOperator` 下的缓存失效逻辑极易出错且会带来全表失效抖动, 不如集中内存强化 `BlockCache` + 块内 Hash Index.
- **备选方案 C: 保持单池纯 LRU `BlockCache`**:
  - **放弃原因**: 无法抵御大范围扫描与大块读取对热点索引及点查块的缓存污染.

## 4. 影响与妥协代价

- **获得收益**: 读路径实现真正无大锁与强一致性快照语义; 写路径在纯 Safe Rust 下保持 Group Commit 吞吐; 混合扫描与点查场景下热块缓存命中率显著提升.
- **妥协与限制**: `WriteThread` 使用 `Arc<WriteSlot>` 替代栈上裸指针会产生极轻量的堆分配或槽位复用池开销; 每次跨线程唤醒仅在批规模超过阈值时启用以权衡调度延迟.
