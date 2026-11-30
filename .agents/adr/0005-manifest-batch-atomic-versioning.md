---
status: Accepted
date: 2026-11-26
components: [common, manifest, db]
related: [0002-multi-instance-and-column-family, 0003-wal-batch-framing-and-recovery]
supersedes:
superseded_by:
reason:
---

# ADR-0005: Manifest 批量原子持久化, 窄锁版本切换与严格 CURRENT 恢复

## 1. 问题与背景

LSM 元数据持久化若采用以下两种常见朴素做法, 会在高并发写入与异常恢复期引发严重问题:
1. 每次状态变更逐条追加 `VersionEdit` 并各自执行 `fsync`, 且在持有大锁期间通过全量 `Version::clone` 构建新版本, 在高频 Flush 与并发 Compaction 期间极易引发 P999 尾延迟毛刺;
2. 缺失 `CURRENT` 文件时通过扫描目录中残存 SST 盲重建版本, 既可能复活已被逻辑删除但尚未物理清理的旧 SST, 又可能掩盖真实的元数据丢失或损坏.

## 2. 最终决策

采用 **批原子 `MANIFEST` 落盘, 窄锁不可变 `Version` 切换与严格 `CURRENT` 恢复**:

1. **帧格式与批量 `VersionEdit`**:
   - `MANIFEST` 复用 `common` 的 `32 KiB` `CRC32C` 分块帧格式;
   - 单条逻辑 Record 承载一次完整的批量 `VersionEdit`, 涵盖 `cf_id`, 多文件 `added_files` (含 `global_seqno` 与属性摘要) / `deleted_files`, `CreateColumnFamily` / `DropColumnFamily`, `log_number`, `next_file_number` 与 `last_sequence`, 保证单批变更原子生效或整体回滚.
2. **无锁构建与批量原子元数据提交**:
   - Flush, Compaction 与外部 SST 导入的 `SSTable` 构建及刷盘全程**无锁**执行;
   - `VersionSet` 提供批量原子接口 `log_and_apply_batch` 将单次多变更合并进单条 `LogRecord` 落盘并执行一次 `fsync`, 随后在极短内存临界区内原子替换不可变 `Arc<Version>` 并发布 `SuperVersion` (跨线程元数据写盘不阻塞前台分配新文件号, 见 [ADR-0009](./0009-adaptive-write-thread-and-nonblocking-write-path.md)).
3. **文件轮转与严格恢复**:
   - 当 `MANIFEST` 文件大小超过 `max_manifest_size` 时, 创建新 `MANIFEST-{num}` 写入当前全部活跃 CF 的全量 `Version` 快照并 `fsync`, 随后通过 `CURRENT.tmp` 写入 -> `fsync` -> `rename` 覆盖 `CURRENT` -> `fsync` 数据目录完成原子切换;
   - 遵循严格元数据完整性原则, 禁止无 `CURRENT` 时的目录盲扫恢复逻辑: 非空数据库目录若缺失或损坏 `CURRENT`, 直接返回 `Error::Corruption`.

## 3. 否决的备选方案

- **备选方案 A: 维持逐条 `VersionEdit` 独立写盘 + `fsync`**:
  - **放弃原因**: 在多 CF 高频 Flush/Compaction 并发场景下造成不必要的磁盘 `fsync` 序列化阻塞与毛刺.
- **备选方案 B: 保留无 `CURRENT` 目录扫描兜底**:
  - **放弃原因**: 目录扫描无法区分已逻辑删除待 GC 的 SST 与活跃 SST, 极易在异常重启后复活脏数据或掩盖真实损坏.

## 4. 影响与妥协代价

- **获得收益**: 极大缩短 `Manifest` 临界区锁持有时间与并发 `fsync` 次数, 显著缓解写盘期尾延迟毛刺; 元数据恢复语义严格一致.
- **妥协与限制**: 单次 `MANIFEST` 落盘失败须保证旧内存态原样不撕裂并触发 `BackgroundError` 中止后续写入; 若未来极高并发多 CF Flush 出现 `MANIFEST fsync` 竞争瓶颈, 可再基于现有 `log_and_apply_batch` 扩展跨线程合并队列.
