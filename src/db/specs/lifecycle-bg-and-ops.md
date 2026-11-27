# 实例生命周期, 后台调度与运维操作契约

定义 `DB` 打开恢复与目录独占 `LOCK`, 事件驱动后台 Flush/Compaction 线程池, `BackgroundError` 降级, `ColumnFamily` 管理, `Checkpoint` 硬链接快照与 `ingest_external_file` 零重写导入契约.

## 1. 打开恢复, 目录锁与后台故障降级

- **独占目录锁**: `DB::open` / `open_cf` 通过 `fs.lock_exclusive(&dir.join("LOCK"))` 持有排他锁, 即使 `use_wal = false` 也阻止多进程并发打开同一数据目录.
- **启动恢复**: 若目录不存在且 `create_if_missing = true`, 调用 `VersionSet::create_new` 初始化默认 CF (`cf_id = 0`, `"default"`); 若存在且 `error_if_exists = true` 返回 `Error::InvalidState`. 否则调用 `VersionSet::recover`; 若扫描到历史 `WAL`, 调用 `VersionSet::advance_next_file_number(max_wal + 1)` 防止文件号回卷复用, 再经 `WalRecoveryIter::open(fs, dir, version_set.min_log_number())` 对每条记录执行 `batch.file_number >= cf_min_log && cur_seq > cf_flushed_seq` 双重过滤重放未持久化批 (保障已刷盘且被 `CompactionFilter` 删除的键重启后绝不复活) 并推进 `committed_sequence` 与新活跃 `WAL`.
- **`BackgroundError` 只读降级**: 后台 Flush 或 Compaction 遭遇任何不可恢复 I/O 或损坏错误时, `DB` 锁定首个错误进入只读故障态, 唤醒所有 `WriteStall` 阻塞写线程并拒绝后续前台写入 (`Error::BackgroundError`), 已持久化及内存数据仍可安全只读.

## 2. 事件驱动后台 Flush 与 Compaction

```mermaid
flowchart LR
  Trig["前台冻结 MemTable 或写入落盘"] --> FlushQ["Flush 工作线程 (Condvar 唤醒)"]
  FlushQ --> L0["写出 L0 SST 并提交 VersionEdit"]
  L0 --> Purge["推进 min_log_number 并回收旧 WAL"]
  Purge --> CompQ["Compaction 工作线程 (Condvar 唤醒)"]
  CompQ --> Job["执行 CompactionJob 并安装 SuperVersion"]
  Job --> Listener["无锁后置回调 CompactionRemovalListener"]
```

- **冻结轮转 WAL**: `freeze_cf_data` / `flush_cf` 在 `WriteThread` 串行上下文内按 `sync_wal` 调用 `rotate_wal_if_non_empty(sync_wal)` 轮转非空活跃 `WAL` (在 `sync=false` 下仅切换并刷新新旧文件句柄, 剥离前台 `sync_all()`), 使新 `MemTable` 绑定新 `log_number`, 避免已刷盘 CF 继续钉住旧 `WAL`. 文件编号通过 `DbInner::alloc_file_number()` (`VersionSet::next_file_number_handle()`) wait-free 原子分配, 避免被后台 `MANIFEST sync_all()` 阻塞.
- **单 CF 严格串行最老优先 Flush**: 每个 CF 维护 `flushing_mem_id`, `last_flushed_mem_id` 与 `flush_cv`, 同一时刻最多一个后台线程刷写该 CF 最老的 `ImmutableMemTable`, 提交 `VersionEdit` 时同步推进 `cf_flushed_seqs`, `last_sequence` 并顺手读取 `min_log_number`; 若 `file_deletions_disabled == 0`, 短持 `wal.lock()` 调用 `take_obsolete` 后在锁外执行 `remove_file`; `flush_cf` 通过 `flush_cv` 阻塞等待目标 `target_mem_id` 完成落盘.
- **严格后置回调**: `CompactionRemovalListener::on_latest_put_removed(cf_id, user_key)` 必须在 `VersionEdit` 落盘且 `SuperVersion` 原子安装**之后**, 且不持有任何内部锁的前提下调用.
- **优雅退出**: `DB::drop` 置 `shutting_down = true`, 先从 `Mutex` 取出 `scheduler` 并立即释放锁, 在不持有任何互斥锁的情况下 `join` 后台线程, 随后在释放 `dir_lock` 前执行收尾 `gc_obsolete_files` 与优雅关闭 `WALManager`; `create_column_family` 同样先释放 `version_set` 锁再获取 `wal` / `cfs` 锁.

## 3. 列族管理, Checkpoint 与外部 SST 导入

- **ColumnFamily 生命周期**: `create_column_family` 分配 `cf_id` 并持久化 `VersionEdit`; `drop_column_family` (禁止删除 `"default"`) 持久化删除标记, 拒绝新读写并安装空 `Version` `SuperVersion`, 物理 SST 清理延迟至在途 `SuperVersion` 释放后执行.
- **`Checkpoint::create`**: 刷盘当前 `WAL` 并持有 `disable_file_deletions()` (`FileDeletionGuard`) 保护硬链接窗口, 硬链接全部存活 SST, 复制当前 `MANIFEST` 与活跃 `WAL`, 写入 `CURRENT` 并 `sync_dir`, 生成完全独立可打开的数据库副本.
- **`ingest_external_file`**: 校验外部 SST 合法性; 若键范围与活跃/冻结 `MemTable` 重叠且 `allow_blocking_flush = true` 先触发同步 Flush (否则报错); 硬链接 (跨文件系统时回退复制+重命名) 为新 `<file_number:06>.sst`, 经 `WriteThread::run_exclusive` 串行分配 `global_seqno`, 选择无重叠最深层 (或 L0) 提交 `VersionEdit` 并原子安装 `SuperVersion`.
