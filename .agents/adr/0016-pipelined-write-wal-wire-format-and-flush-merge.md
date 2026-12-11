---
status: Accepted
date: 2026-12-11
components: [common, wal, memtable, manifest, db]
related: [0003-wal-batch-framing-and-recovery, 0009-adaptive-write-thread-and-nonblocking-write-path, 0010-prefix-bloom-parsed-cache-and-lockfree-read]
supersedes:
superseded_by:
reason:
---

# ADR-0016: 两阶段流水线写入, 预编码 WAL 线格式与多 Immutable 合并 Flush

## 1. 问题与背景

在并发随机写与小批高频写入场景 (`fillrandom`, `overwrite`, `readwhilewriting`) 下, 传统单阶段 Group Commit 与全量 `Vec<BatchOpRef>` 临时编码路径暴露出四类瓶颈:
1. `Leader` 在 `WAL` 刷盘期间阻塞整组提交且 `MemTable` 写入串行化, 大批组下多核扩展性受限;
2. 写入请求先在堆上构造操作枚举, 再于 `WriteThread` 锁内二次拷贝编码至 `WALManager` 缓冲区, 频繁触发小对象堆分配与 `write()` 系统调用次数膨胀;
3. 连续突增写冻结出多个 `ImmutableMemTable` 时逐个 Flush 会写出大量小 `L0` SST 并重复放大后续 `Compaction`;
4. 默认 `use_fsync = true` 对每个 `WAL` / `MANIFEST` 元数据页执行全量 `fsync()`, 在默认无显式 `sync` 要求的稳态下产生显著尾部抖动.

## 2. 最终决策

1. **两阶段 `Pipelined Write` (`WriteThread`)**:
   - `WriteThread` 将 `WAL` 追加 (`Leader` 执行) 与 `MemTable` 写入解耦为前后重叠的两阶段流水线;
   - 当组内操作总数达到 `PARALLEL_MEMTABLE_MIN_OPS = 16` 且未开启 `disable_wal` 混合屏障冲突时, 唤醒随行写线程并行写入 `MemTable`, 小于该阈值保持 `Leader` 串行直写以规避调度开销;
   - 线程局部 `WRITE_SLOT_CACHE` 复用写入槽位并在 `submit_queued_slot` 返回后立即清理或分离 `payload`, 防止长时间驻留大批量载荷内存.
2. **预编码 `WAL` 线格式 + `write_all_vectored` 零拷贝落盘**:
   - `WriteBatch` 与 `SinglePut` 在入队前直接按 `BatchRecord` 线格式编码至紧凑连续缓冲或线程局部 `VALUE_SLAB` (`encode_op_bytes_mut` 执行严格 `u32` 长度边界检查);
   - `WALManager::append_preencoded_slices` 仅前置 12B `BatchRecord` 头部并调用 `LogFrameWriter::add_record_slices` -> `WritableFile::write_all_vectored` (`writev`) 一次提交跨槽位切片;
   - 注意权衡: 相比 `ADR-0010` 中的无锁只读假设, `WriteBatch::*_cf_bytes` 采用紧凑字节缓冲替代逐条堆对象 (`CompactBatch`), 入队即完成校验与字节统计 (`logical_bytes`), 将编码 CPU 开销摊还到调用线程.
3. **多 `ImmutableMemTable` 合并 `Flush` 与 32B 内联 `MemKey`**:
   - `MemKey` 对总长度 `<= 32B` 的常见小键启用栈内内联缓冲, 消除并发跳表插入时的堆分配;
   - 后台 `Flush` 一次性排空当前全部可刷盘的 `ImmutableMemTable` 并行归并写出单个 `L0` SST, 结合 `Snapshot` 条带 (`snapshot_seqs`) 就地折叠/去重历史版本.
4. **默认 `use_fsync = false` (`sync_data`)**:
   - `DbOptions::use_fsync` 默认设为 `false`, 持久化刷盘调用 `sync_data()` (`fdatasync`), 仅目录重命名等元数据关键路径保留 `sync_all()`.

## 3. 否决的备选方案

以下 4 项方案均经过基准或原型实测验证并被明确否决:

- **备选方案 A: 将并行阈值设为 `PARALLEL_MEMTABLE_MIN_OPS = 2`**:
  - **否决原因**: 实测在常见 2~8 线程小批并发下吞吐反而出现 **4x 退化**, 线程唤醒与栅栏同步开销远超并行插入跳表的收益.
- **备选方案 B: 自旋等待 `MAX_SPIN_ITERS = 2048`**:
  - **否决原因**: 在 2 核容器 (`--cpus=2`) 压测环境下造成严重空转 CPU 争抢与尾延迟恶化, 维持克制的短自旋后让出 `Condvar` 挂起.
- **备选方案 C: 使用 `File::set_len` 预分配 `WAL` 文件**:
  - **否决原因**: 纯 Safe Rust (`#![forbid(unsafe_code)]`) 下无法直接调用平台 `fallocate`, `File::set_len` 会拉大文件物理长度与尾部零填充, 破坏 `total_wal_bytes == disk_bytes` 计量准确性及 `WAL` EOF 截断恢复逻辑.
- **备选方案 D: Phase 1C 自研 `ArenaSkipList` 替换 `crossbeam-skiplist`**:
  - **否决原因**: 前置假设坍塌 (Premise Collapse) —— 在消除 `WAL` 序列化与 `MemKey` 堆分配后剖析显示 `crossbeam-skiplist` 并非热点瓶颈, 自研安全跳表收益远低于维护复杂度, 故完整回滚保留 `crossbeam-skiplist`.

## 4. 影响与妥协代价

- **正面收益**: `WAL` 写入零二次拷贝且系统调用与 Group 大小解耦; 常见小键写入免堆分配; 突发流量下 `L0` 文件数显著下降; 写停顿与多 CF 原子校验边界清晰化 (`logical_write_bytes` 不再误计 `WAL` 帧头开销).
- **妥协代价**: `DbOptions::use_fsync = false` 将全量元数据 `fsync` 变为可选开关; `WriteBatch` 内部不再保留可直接修改的高层枚举数组, 二次解析或校验必须在预编码期通过 `validate_bounds` / `checked_u32_len` 严格把关; `WRITE_SLOT_CACHE` 与 `VALUE_SLAB` 依赖线程局部缓存复用, 提交后必须显式剥离 `payload` 才能保证内存即时归还.
