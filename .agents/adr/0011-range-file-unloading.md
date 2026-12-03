---
status: Accepted
date: 2026-12-03
components: [db, manifest]
related: [0005-manifest-batch-atomic-versioning, 0008-sst-reader-cache-and-deferred-file-gc]
supersedes:
superseded_by:
reason:
---

# ADR-0011: 半开区间整文件卸载原语 (`delete_files_in_range_cf`)

## 1. 问题与背景

当上层分布式系统在共享 `DB` 中按连续 `UserKey` 区间搬移或下线数据分片时, 仅依赖 `RangeTombstone` 或 `CompactionFilter` 存在显著的空间滞留问题:
1. 写入 `RangeTombstone` 后, 物理磁盘空间必须等待后续多轮 `Compaction` 触发并落底后才能释放, 高水位扩容期间可能因空间放大撑爆磁盘;
2. 若在未隔离并发 `Compaction` 与跨边界 `SSTable` 的前提下强行删除文件, 会破坏 `VersionSet` 一致性或误删相邻区间的存活数据.

## 2. 最终决策

1. **新增通用同步原语 `DB::delete_files_in_range_cf(&self, cf: &ColumnFamilyHandle, begin_key: &[u8], end_key: &[u8]) -> Result<usize>`**:
   - 严格采用半开区间语义 `[begin_key, end_key)`; 当 `begin_key >= end_key` 时为空操作并返回 `Ok(0)`.
2. **严格文件筛选与零误删不变量**:
   - 仅扫描 `L1` 及以上层级 (`lvl >= 1`), 绝不卸载可能键区间重叠的 `L0` 文件;
   - 仅卸载同时满足以下全部条件的 `SSTable`:
     - 未处于 `compacting_files` 占用集合中;
     - `has_range_tombstones == false` (防止提前移除覆盖区间外旧版本的 `RangeTombstone`);
     - `smallest_user_key() >= begin_key` 且 `largest_user_key() < end_key` (严格完全落入半开区间).
3. **原子元数据提交与延迟物理回收**:
   - 按 `version_set -> compacting_files -> cf.state` 固定锁序采集目标文件并构造单条 `VersionEdit::deleted_files`, 经 `VersionSet::log_and_apply` 原子落盘 `Manifest` 并发布新 `SuperVersion`;
   - 释放元数据锁后登记至 `obsolete_ssts` 并触发 `gc_obsolete_files`, 保障在途 `DBIterator` 引用的 `SuperVersion` 释放前不物理删盘.
4. **明确 `Snapshot` 可见性契约**:
   - 因 `Snapshot` 仅锁定 `SequenceNumber` 而不持有历史 `Version`, 本原语会立即令该区间内已卸载 `SSTable` 对既有 `Snapshot` 的后续新查询不可见 (在途 `DBIterator` 仍安全可读); 调用方必须仅对不再需要历史快照访问的静默区间调用.

## 3. 否决的备选方案

- **备选方案 A: 仅靠 `delete_range_cf` + 手动 `compact_range_cf`**:
  - **放弃原因**: `compact_range_cf` 会重写区间边界内全部数据与墓碑, 在磁盘高水位扩容场景下先引发额外写放大与瞬时空间尖峰, 无法做到秒级零重写释放.
- **备选方案 B: 允许卸载 `L0` 或自动裁剪跨边界 `SSTable`**:
  - **放弃原因**: `L0` 文件键范围相互重叠且包含最新未归并状态, 裁剪跨边界文件本质等价于同步压实, 破坏本原语 O(1) 元数据卸载的简单性与安全性.

## 4. 影响与妥协代价

- **获得收益**: 上层搬移或清理连续区间数据时可秒级零重写卸载绝大多数 `L1+` `SSTable`, 彻底消除高水位磁盘滞留风险; 复用既有 `VersionEdit` 与 `gc_obsolete_files` 基础设施, 零新文件格式变更.
- **妥协与限制**: 区间两端跨边界 `SSTable` 与 `L0` 残余数据仍需由调用方配合 `RangeTombstone` 或 `CompactionFilter` 兜底清理; 调用方须遵守不与活跃 `Snapshot` 并发读取同一待卸载区间的契约.
