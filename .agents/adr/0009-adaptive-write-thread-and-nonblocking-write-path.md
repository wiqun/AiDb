---
status: Accepted
date: 2026-11-27
components: [wal, manifest, memtable, db]
related: [0003-wal-batch-framing-and-recovery, 0005-manifest-batch-atomic-versioning, 0006-superversion-cache-and-group-commit]
supersedes:
superseded_by:
reason:
---

# ADR-0009: 自适应 Safe WriteThread, 并行跳表与非阻塞无同步写路径

## 1. 问题与背景

高并发写压测下, 初版纯 `Mutex + Condvar` `WriteThread` 与前台同步路径暴露出两大瓶颈:
1. **无 `fsync` 高并发吞吐偏低**: 8 线程 `S1-gc-batch-nosync` 仅为 `RocksDB` 的 `30%` (`39.3K` vs `121.2K batch/s`), `S5-hot-merge` 仅为 `17%` (`85.7K` vs `561.5K QPS`), 源于粗粒度 `Mutex` 争用, 每槽位 `Arc`/载荷 `Vec` 堆分配, 串行写 `MemTable` 与 `Condvar` 频繁 `futex` 切换;
2. **批写尾延迟毛刺 (`Max 17.3 ms`)**: `sync=false` 前台冻结轮转 `WAL` 仍触发 `sync_all()`, `VersionSet` 持锁执行 `MANIFEST sync_all()` 阻塞前台文件号分配, 且 `WAL` 锁内直接执行物理 `remove_file()`.

## 2. 最终决策

在严格维持 `#![forbid(unsafe_code)]` 的前提下, 演进写入协调器并剥离前台非必要阻塞:

1. **纯 Safe Rust 自适应 `WriteThread` 与并行跳表**:
   - 保持安全的协作队列, 引入原子槽位状态机与三阶段自适应等待 (短用户态自旋 -> `!sync` 下的自适应让出 -> 私有 `Condvar` 睡眠回退);
   - 增加无竞争单写直通路径 (跳过槽位分配) 与单条写零 `Vec` 堆分配载荷; 对默认 `ColumnFamily` 大批量并发写组 (`slots >= 2` 且总操作 `>= 16`) 启用多写者并行写入无锁跳表 (`MemTable::apply_batch`), 并将 `WAL` 写入合并为单次物理帧写出系统调用.
2. **剥离前台非必要同步与锁外磁盘清理**:
   - `VersionSet` 暴露 wait-free `AtomicU64` 文件编号分配器, 确保后台 `MANIFEST sync_all()` 永不阻塞前台文件号分配;
   - `sync=false` 前台冻结轮转 `WAL` 跳过旧文件 `sync_all()` (`rotate_with_sync(false)`);
   - `WALManager::take_obsolete` 仅在锁内摘除元数据, 物理 `remove_file()` 移至锁外执行.

## 3. 否决的备选方案

- **备选方案 A: 退回 RocksDB 式栈上裸指针无锁链表 (`unsafe`)**:
  - **放弃原因**: 违反全仓 `#![forbid(unsafe_code)]` 安全红线, 栈指针生命周期管理脆弱, 且实测纯 Safe Rust 状态机已可显著反超 `RocksDB`.
- **备选方案 B: 始终走 `Condvar` 阻塞或引入重型跨线程 `Manifest` 合并队列**:
  - **放弃原因**: 无 `fsync` 高频并发写下纯 `Condvar` 带来剧烈上下文切换抖动; 而 wait-free 文件号分配已彻底消除前台被后台 `MANIFEST` 刷盘阻塞的痛点, 无需引入额外复杂合并队列.

## 4. 影响与妥协代价

- **获得收益**: 8 线程批写吞吐提升 `3.93x` (`167.1K batch/s`, `1.64x` vs `RocksDB`), `S5-hot-merge` 提升 `8.64x` (`762.8K QPS`), 批写 `P999` 尾延迟从 `720 us` / `Max 17.3 ms` 收敛至 `242 us` (`2.52x` 优于 `RocksDB`).
- **妥协与限制**: 三阶段自适应自旋在宿主机 CPU 严重超卖时可能产生轻微空转开销, 依赖让出信用退避机制自动回退至 `Condvar`.
