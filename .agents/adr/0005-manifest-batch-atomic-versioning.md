---
status: Accepted
date: 2026-11-26
components: [common, manifest, db]
related: [0002-multi-instance-and-column-family, 0003-wal-batch-framing-and-recovery]
supersedes:
superseded_by:
reason:
---

# ADR-0005: Manifest 批量原子持久化, 合并提交与严格 CURRENT 恢复

## 1. 问题与背景

`aidb-origin` 的元数据持久化存在两处突出短板:
1. `VersionSet::apply_edit` 逐条追加 `VersionEdit` 并各自执行 `fsync`, 且在持有大锁期间通过全量 `Version::clone` 构建新版本, 在高频 Flush 与并发 Compaction 期间容易引发 P999 尾延迟毛刺;
2. 缺失 `CURRENT` 文件时通过扫描目录中残存 SST 重建版本, 既可能复活已被逻辑删除但尚未物理清理的旧 SST, 又可能掩盖真实的元数据丢失或损坏.

## 2. 最终决策

采用 **批合并原子 `MANIFEST` 落盘, 窄锁不可变 `Version` 切换与严格 `CURRENT` 恢复**:

1. **帧格式与批量 `VersionEdit`**:
   - `MANIFEST` 复用 `common` 的 `32 KiB` `CRC32C` 分块帧格式;
   - 单条逻辑 Record 承载一次完整的批量 `VersionEdit`, 涵盖 `cf_id`, 多文件 `added_files` (含 `global_seqno` 与属性摘要) / `deleted_files`, `CreateColumnFamily` / `DropColumnFamily`, `log_number`, `next_file_number` 与 `last_sequence`, 保证单批变更原子生效或整体回滚.
2. **无锁构建与并发元数据合并提交**:
   - Flush, Compaction 与外部 SST 导入的 `SSTable` 构建及刷盘全程**无锁**执行;
   - 元数据提交进入串行 `Manifest` 写队列: 若多个后台任务的变更同时就绪, Leader 负责将其批量编码进单次 `MANIFEST` 写入并执行**一次 `fsync`**, 随后在极短内存临界区内生成新的不可变 `Arc<Version>` 并原子发布 `SuperVersion`.
3. **文件轮转与严格恢复**:
   - 当 `MANIFEST` 文件大小超过 `max_manifest_size` 时, 创建新 `MANIFEST-{num}` 写入当前全部活跃 CF 的全量 `Version` 快照并 `fsync`, 随后通过 `CURRENT.tmp` 写入 -> `fsync` -> `rename` 覆盖 `CURRENT` -> `fsync` 数据目录完成原子切换;
   - 遵循零历史包袱原则, 彻底移除无 `CURRENT` 目录盲扫恢复逻辑: 非空数据库目录若缺失或损坏 `CURRENT`, 直接返回 `Error::Corruption`.

## 3. 否决的备选方案

- **备选方案 A: 维持逐条 `VersionEdit` 独立写盘 + `fsync`**:
  - **放弃原因**: 在多 CF 高频 Flush/Compaction 并发场景下造成不必要的磁盘 `fsync` 序列化阻塞与毛刺.
- **备选方案 B: 保留无 `CURRENT` 目录扫描兜底**:
  - **放弃原因**: 目录扫描无法区分已逻辑删除待 GC 的 SST 与活跃 SST, 极易在异常重启后复活脏数据或掩盖真实损坏.

## 4. 影响与妥协代价

- **获得收益**: 极大缩短 `Manifest` 临界区锁持有时间与并发 `fsync` 次数, 显著缓解写盘期尾延迟毛刺; 元数据恢复语义严格一致.
- **妥协与限制**: 并发合并提交要求串行写队列具备清晰的错误归因机制 — 一旦 `MANIFEST` 落盘失败, 参与本批的所有提交通知均须触发 `BackgroundError` 并中止写入.
