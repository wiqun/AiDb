---
status: Accepted
date: 2026-11-27
components: [sstable, compaction, db]
related: [0004-sstable-storage-format, 0006-superversion-cache-and-group-commit]
supersedes:
superseded_by:
reason:
---

# ADR-0008: SstReaderCache 无锁读缓存与 SuperVersion 弱引用延迟文件回收

## 1. 问题与背景

高并发多 `SSTable` 双引擎压测暴露了两类深层读路径与生命周期架构问题:
1. **多 `SSTable` 读路径元块重解码放大**: 在 `80K` 键规模产生多个 `L1+` `SSTable` 后, 热点点查吞吐跌至 `63.8K QPS` (`RocksDB` 的 `3.1%`), 根因是每次点查均重新打开并解析 `SSTableReader` 的 `Footer`, `IndexBlock`, `Filter` 与 `RangeTombstone`;
2. **并发压实与在途迭代器竞态 (`ENOENT`)**: 高步数并发随机压测下, 后台压实安装新 `SuperVersion` 后立即物理删除旧 `SSTable` 并驱逐缓存, 导致仍在遍历旧视图的在途 `DBIterator` 在延迟切换文件时触发 `No such file or directory`.

## 2. 最终决策

采用 **分片无锁 `SstReaderCache`** 与 **每 `ColumnFamily` 弱引用追踪延迟文件回收**:

1. **16 分片无锁 `SstReaderCache`**:
   - 在 `sstable` 引入按 `max_open_files` 有界淘汰的 16 分片 `SstReaderCache`, 读热路径无互斥锁竞争直接复用已解析的 `Arc<SSTableReader>` (`Footer`, `IndexBlock`, `Filter`, `RangeTombstone`);
   - `compaction::LevelConcatIterator` 与 `db` 点查/扫描路径统一通过 `SstReaderCache` 打开与复用句柄, 并在 `LevelConcatIterator` 内按单文件精确隔离 `global_seqno`.
2. **`SuperVersion` 弱引用注册表与延迟回收**:
   - 每个 `ColumnFamily` 在安装新 `SuperVersion` 前登记弱引用 (`Weak<SuperVersion>`), 前台读路径保持零热锁;
   - `gc_obsolete_files` 遵守 `FileDeletionGuard` 保护窗口并升级所有存活弱引用汇总引用文件集合 (顺手裁剪已释放的死引用); 仅当旧文件脱离活跃 `VersionSet`, 不在压实输入集合且无任何在途 `SuperVersion` 引用时, 在释放锁后执行物理删除并同步驱逐 `SstReaderCache` 与 `TableCache`;
   - `DBIterator::drop` 在释放持有的 `SuperVersion` 后, 若仍存在待回收过时 `SSTable`, 立即触发延迟补扫.

## 3. 否决的备选方案

- **备选方案 A: 将解析后的 `SSTableReader` 合并塞入 `TableCache` 或 `BlockCache`**:
  - **放弃原因**: `TableCache` 定位为底层 `RandomAccessFile` 句柄缓存 (`cache` 层不得反向依赖 `sstable`); `BlockCache` 按字节容量驱逐, 不适合托管结构化 `SSTableReader` 句柄及其生命周期.
- **备选方案 B: 为每个 `SSTable` 文件维护全局引用计数互斥锁**:
  - **放弃原因**: 每次点查与迭代器打开/释放均争用全局文件锁, 直接破坏 `SuperVersion` 无大锁高并发读优势.

## 4. 影响与妥协代价

- **获得收益**: `80K` 多 `SSTable` 热点点查从 `63.8K` 跃升至 `2.92M+ QPS` (`1.29x` vs `RocksDB`), 并发读, 压实与删列族交织下彻底根治 `ENOENT`.
- **妥协与限制**: 需额外维护弱引用注册表的惰性裁剪与 `DBIterator::drop` 延迟补扫逻辑; 长生命周期迭代器或 `Snapshot` 会延迟其所引用旧 `SSTable` 的物理磁盘空间释放.
