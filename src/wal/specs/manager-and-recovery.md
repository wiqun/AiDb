# wal: 日志管理, 轮转回收与流式崩溃恢复规约

定义 `WALManager` 的顺序写/预分配/优雅轮转/多 CF 安全回收机制, 以及 `WalRecoveryIter` 的有界流式崩溃恢复协议. 对应测试见 [manager-and-recovery-test.md](./manager-and-recovery-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Open["WalRecoveryIter::open"] --> Scan["scan_wal_files 升序过滤 >= min_log"]
    Scan --> Stream["next_batch 流式解码 BatchRecord"]
    Stream -->|非末文件 TruncatedTail| Corrupt["Error::Corruption"]
    Stream -->|末文件 TruncatedTail| Heal["truncate(valid_offset) + sync_all"]
    Heal --> Mgr["WALManager 顺序追加与按需轮转"]
    Mgr -->|rotate| TruncOld["关闭前 truncate + sync_all"]
```

- **职责与边界**: `wal` **不持有数据目录独占 `LOCK`** (由 `db` 持有), 不私自分配全局文件号; `WALManager::open` 与 `rotate` 均由上层传入递增的 `file_number`, 避免与 `SSTable` / `MANIFEST` 编号冲突.
- **优雅轮转截断不变量**: 启用预分配时活跃 `WAL` 末尾可能存在未写入区域; `WALManager::rotate(new_file_number)` 在切换新文件前必须对旧文件执行 `truncate(written_bytes)` + `sync_all()`, 保证全部已归档 `WAL` 文件在精确 `Eof` 结束.
- **多 CF 回收与总量水位**: `purge_obsolete(min_log_number)` 仅删除编号 `< min_log_number` 的已归档文件 (绝不删除当前活跃 `WAL`); 当 `total_wal_bytes` 超过 `max_total_wal_size` 时, `AppendOutcome.exceeds_total_wal_limit = true` 触发上层对钉住最老 `WAL` 的冷 CF 执行强制 Flush.
- **流式恢复与完整性红线**: `WalRecoveryIter` 按批流式输出, 不将历史 `WAL` 全量物化进 `Vec`; 仅在**最后一个 `WAL` 文件**末尾遇到 `TruncatedTail` 时执行截断自愈, 非末尾文件的截断或任何位置的损坏块一律返回 `Error::Corruption`.

## 2. 数据结构与字段定义

| 类型 / 字段 | 说明与约束 |
| :--- | :--- |
| 文件命名 | `wal_{file_number:06}.log`, 仅匹配精确格式的文件名 |
| `WalConfig` | `{ max_wal_size: u64, max_total_wal_size: u64, preallocate_size: u64, sync_on_write: bool }` |
| `WalFileMeta` | `{ file_number: u64, file_size: u64, path: PathBuf }` |
| `AppendOutcome` | `{ file_number: u64, bytes_written: usize, needs_rotate: bool, total_wal_bytes: u64, exceeds_total_wal_limit: bool }` |
| `RecoveredBatch` | `{ pub file_number: u64, pub record: BatchRecord }` |
| `RecoveryReport` | `{ files_scanned: usize, batches_replayed: u64, bytes_replayed: u64, max_sequence: SequenceNumber, truncated_tail: Option<(u64, u64)> }` |

## 3. 接口定义与行为约定

```rust
pub fn wal_path(dir: &Path, file_number: u64) -> PathBuf;
pub fn parse_wal_filename(filename: &str) -> Option<u64>;
pub fn scan_wal_files(fs: &dyn FileSystem, dir: &Path) -> Result<Vec<WalFileMeta>>;

impl WALManager {
    pub fn open(
        fs: Arc<dyn FileSystem>,
        dir: &Path,
        file_number: u64,
        config: WalConfig,
        stats: Option<Arc<Statistics>>,
    ) -> Result<Self>;
    pub fn append_batch(&mut self, first_seq: SequenceNumber, ops: &[BatchOpRef<'_>], sync: bool) -> Result<AppendOutcome>;
    pub fn append_encoded(&mut self, encoded_batch: &[u8], sync: bool) -> Result<AppendOutcome>;
    pub fn sync(&mut self) -> Result<()>;
    pub fn rotate(&mut self, new_file_number: u64) -> Result<()>;
    pub fn purge_obsolete(&mut self, min_log_number: u64) -> Result<Vec<u64>>;
    pub fn active_file_number(&self) -> u64;
    pub fn oldest_wal_number(&self) -> u64;
    pub fn total_wal_bytes(&self) -> u64;
    pub fn active_wal_bytes(&self) -> u64;
    pub fn archived_wals(&self) -> &[WalFileMeta];
    pub fn close(self) -> Result<()>;
}

impl WalRecoveryIter {
    pub fn open(
        fs: Arc<dyn FileSystem>,
        dir: &Path,
        min_log_number: u64,
        stats: Option<Arc<Statistics>>,
    ) -> Result<Self>;
    pub fn next_batch(&mut self) -> Result<Option<RecoveredBatch>>;
    pub fn report(&self) -> &RecoveryReport;
}
```
