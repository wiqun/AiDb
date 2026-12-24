# db: 实例生命周期, 后台调度与运维操作规约

定义 `DB` 打开恢复与目录独占 `LOCK`, 事件驱动后台 Flush/Compaction 线程池, `BackgroundError` 降级, `ColumnFamily` 管理, `Checkpoint` 硬链接快照与 `ingest_external_file` 零重写导入契约. 对应测试见 [lifecycle-bg-and-ops-test.md](./lifecycle-bg-and-ops-test.md).

## 1. 打开恢复, 目录锁与后台故障降级

- **独占目录锁**: `DB::open` / `open_cf` 通过 `fs.lock_exclusive(&dir.join("LOCK"))` 持有排他锁, 即使 `use_wal = false` 也阻止多进程并发打开同一数据目录.
- **启动恢复**: 若目录不存在且 `create_if_missing = true`, 调用 `VersionSet::create_new` 初始化默认 CF (`cf_id = 0`, `"default"`); 若存在且 `error_if_exists = true` 返回 `Error::InvalidState`. 否则调用 `VersionSet::recover`; 若扫描到历史 `WAL`, 调用 `VersionSet::advance_next_file_number(max_wal + 1)` 防止文件号回卷复用, 再经 `WalRecoveryIter::open(fs, dir, version_set.min_log_number())` 按目标列族最小未刷 `WAL` 编号与已刷盘序列号水位双重过滤重放未持久化批 (保障已刷盘且被 `CompactionFilter` 删除的键重启后绝不复活) 并推进已提交序列号与新活跃 `WAL`, 并在打开 `WALManager` 后立即调用 `purge_obsolete(min_log)` 清理 `< min_log` 的历史孤儿 `WAL`.
- **`BackgroundError` 只读降级**: 后台 Flush 或 Compaction 遭遇任何不可恢复 I/O 或损坏错误时, `DB` 锁定首个错误进入只读故障态, 唤醒所有 `WriteStall` 阻塞写线程并拒绝后续前台写入 (`Error::BackgroundError`), 已持久化及内存数据仍可安全只读.

## 2. 事件驱动后台 Flush 与 Compaction

```mermaid
flowchart LR
  Trig["前台冻结 MemTable 或写入落盘"] --> FlushQ["Flush 工作线程 (条件等待唤醒)"]
  FlushQ --> L0["写出 L0 SST 并提交 VersionEdit"]
  L0 --> Purge["推进 min_log_number 并回收旧 WAL"]
  Purge --> CompQ["Compaction 工作线程 (条件等待唤醒)"]
  CompQ --> Job["执行 CompactionJob 并安装 SuperVersion"]
  Job --> Listener["无锁后置回调 CompactionRemovalListener"]
```

- **冻结轮转 WAL**: 冻结列族或显式 `flush_cf` 在 `WriteThread` 串行上下文内按 `sync_wal` 轮转非空活跃 `WAL` (在 `sync=false` 下仅切换并刷新新旧文件句柄, 剥离前台 `sync_all()`), 使新 `MemTable` 绑定新 `log_number`, 避免已刷盘 CF 继续钉住旧 `WAL`. 文件编号通过 wait-free 原子计数器分配, 避免被后台 `MANIFEST sync_all()` 阻塞.
- **单 CF 严格串行最老优先合并 Flush**: 同一时刻最多一个后台线程按最老优先顺序排空并合并刷写同一列族当前全部可刷盘的 `ImmutableMemTable` 为单个 L0 `SSTable`, 写出时按活跃 `Snapshot` 条带跳过同 `UserKey` 已被 `Put`/`Delete` 遮蔽的历史版本 (完整保留 `MergeOperand` 与 `RangeTombstone`); 提交 `VersionEdit` 时同步推进各列族已刷盘序列号水位, `last_sequence`, 将活跃与冻结内存表均为空的其它存活列族 `log_number` 一并推进至当前活跃 `WAL` 编号 (防止空冷列族钉死旧 `WAL`), 并读取 `min_log_number`; 在未禁用文件删除时, 短持 `WALManager` 锁摘除过时记录后在锁外执行物理 `remove_file`; 显式 `flush_cf` 通过条件变量阻塞等待目标内存表完成落盘.
- **手动 Compaction 锁内挑选与 `L1+` 输出区间互斥**: `compact_range_cf` 将 `CompactionPicker::pick_manual_compaction` 纳入 `lock_compacting()` 临界区内原子完成 (消除与后台 `TrivialMove` 的 TOCTOU 竞态), 并对 `output_level >= 1` 登记输出键区间互斥锁阻止重叠文件或区间并发落入同层.
- **严格后置回调与跨 CF 点查**: `CompactionRemovalListener::on_latest_put_removed(cf_id, user_key)` 必须在 `VersionEdit` 落盘且 `SuperVersion` 原子安装**之后**, 且不持有任何内部锁的前提下调用 (直接透传纯净 `UserKey`); `CompactionPointReader::get_cf(cf_id, user_key)` 支持压实过滤器无锁跨列族点查最新已提交版本 (不计入前台 `Get` 指标, 目标列族已删除时返回 `Error::ColumnFamilyDropped`).
- **显式 WAL 刷盘**: `DB::sync_wal()` 同步补刷非同步轮转遗留的归档 `WAL`, 刷盘当前活跃 `WAL` 并按需 `sync_dir()`, `use_wal = false` 时为空操作, 后台已进入 `BackgroundError` 时直接返回该错误.
- **多列族刷盘屏障与持久化水位**: `DB::flush_cfs(cfs)` 在单次 `WriteThread` 独占屏障内冻结全部目标列族活跃 `MemTable`, 随后等待各列族落盘并以 `Manifest` 持久化提交; 返回时调用前已提交到目标列族的全部写入均已持久化; `DB::flush_all_cfs()` 对全部存活列族执行同一屏障; `DB::flushed_sequence_cf(cf)` 返回 `Manifest` 中该列族已持久化的 `flushed_seq` 水位, `DB::durable_sequence()` 返回 `Manifest` 已持久化的全局 `last_sequence` 上界.
- **优雅退出**: `DB::drop` 置关闭标志后, 先释放内部互斥锁再等待后台线程退出, 随后在释放目录 `LOCK` 前执行收尾垃圾回收与优雅关闭 `WALManager`; `create_column_family` 同样遵循先释放元数据版本锁再获取日志与列族表锁的分层加锁顺序, 防止 AB-BA 死锁.

## 3. 列族管理, Checkpoint 与外部 SST 导入

- **ColumnFamily 生命周期**: `create_column_family` 分配 `cf_id` 并持久化 `VersionEdit`; `drop_column_family` (禁止删除 `"default"`) 持久化删除标记, 拒绝新读写并安装空 `Version` `SuperVersion`, 物理 SST 清理延迟至在途 `SuperVersion` 释放后执行.
- **`Checkpoint::create`**: 刷盘当前 `WAL` 并持有文件删除保护窗口防止硬链接期间旧 SST 与旧 `WAL` 被删 (窗口释放时同步补扫过期 SST 与 `< min_log` 过期 `WAL`), 硬链接全部存活 SST, 复制当前 `MANIFEST` 与活跃 `WAL`, 写入 `CURRENT` 并 `sync_dir`, 生成完全独立可打开的数据库副本.
- **`ingest_external_file`**: 校验外部 SST 合法性; 若键范围与活跃/冻结 `MemTable` 重叠且 `allow_blocking_flush = true` 先触发同步 Flush (否则报错); 硬链接 (跨文件系统时回退复制+重命名) 为新 `<file_number:06>.sst`, 经写入管线独占屏障串行分配 `global_seqno`, 选择无重叠最深层 (或 L0) 提交 `VersionEdit` 并原子安装 `SuperVersion`.
- **`delete_files_in_range_cf`**: 按半开区间 `[begin_key, end_key)` 扫描 `L1+` 层级, 按 `version_set -> compacting_files -> cf.state` 锁序原子卸载未在压实, 不含 `RangeTombstone` 且完全落入区间的 `SSTable`, 更新 `SuperVersion` 并经 `FileLifecycle::try_gc` 延迟物理删盘 (保留在途 `DBIterator` 读安全, 不保证既有 `Snapshot` 对已卸载区间的后续可见性).
- **`DB::storage_metrics`**: 无锁/轻锁采集各存活列族的 `SuperVersion` 层级 SST 文件数与字节数, 近似键数 (`estimate_num_keys`), 活跃/冻结 `MemTable` 字节, `pending_compaction_bytes`, `live_super_versions`, 以及全局 `latest_sequence`, 活跃 `Snapshot` 数, 后台运行中与累计 `flush_count`/`compaction_count`, `has_background_error` 与无锁读取的当前存活 `total_wal_bytes`/`wal_file_count`.
