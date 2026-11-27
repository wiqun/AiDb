# manifest: 版本集合持久化, 合并提交与原子轮转规约

定义 `VersionSet` 的批量原子 `MANIFEST` 落盘, `CURRENT` 原子切换与严格恢复协议. 对应测试见 [version-set-and-rotation-test.md](./version-set-and-rotation-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Batch["log_and_apply_batch"] --> Validate["1. 预校验与构建新内存态"]
    Validate -->|成功| Write["2. 单次 LogRecord 写 MANIFEST + sync_all"]
    Write -->|成功| Publish["3. 原子替换内存态"]
    Publish -->|达到 max_manifest_size| Snap["写新 MANIFEST 全量快照 + sync_all"]
    Snap --> Current["写 CURRENT.tmp + sync_all -> rename -> sync_dir"]
```

- **先验证, 再落盘, 后切内存原子不变量**: `log_and_apply_batch` 将多组 `VersionEdit` 合并为单条 `LogRecord` 写盘; 磁盘 `sync_all()` 失败时旧内存态保持原样不撕裂; 禁止删除内置 `"default"` (`cf_id = 0`) 列族.
- **严格 `CURRENT` 恢复**: `VersionSet::recover` 读取并校验 `CURRENT` 指向的活跃 `MANIFEST-{num:06}`, 经 `LogFrameReader` 顺序重放; 仅末尾 `TruncatedTail` 执行物理截断自愈; 非空目录缺失 `CURRENT`, 缺少 `"default"` 列族或中间损坏记录一律返回 `Error::Corruption`, 彻底废除无 `CURRENT` 目录盲扫兜底.
- **多 CF WAL 与孤儿 SST 辅助**: 提供 `min_log_number()`, `coldest_cf_for_wal()` 与 `live_file_numbers()` 支撑安全的 `WAL` 回收与启动孤儿文件清理; 快照轮转 (`rotate_manifest`) 完整保留各列族 `flushed_seq` 水位, 提供 `advance_next_file_number(min_next)` 防止崩溃重启后 WAL 编号回卷冲突.

## 2. 数据结构与文件命名

| 项 | 规则与约束 |
| :--- | :--- |
| 文件命名 | `MANIFEST-{file_number:06}`, `CURRENT`, `CURRENT.tmp` |
| `ManifestConfig` | `{ max_manifest_size: usize, default_max_levels: usize }` |

## 3. 接口定义与行为约定

```rust
pub fn manifest_path(dir: &Path, file_number: u64) -> PathBuf;
pub fn parse_manifest_filename(filename: &str) -> Option<u64>;
pub fn current_path(dir: &Path) -> PathBuf;
pub fn current_exists(fs: &dyn FileSystem, dir: &Path) -> bool;

impl VersionSet {
    pub fn create_new(fs: Arc<dyn FileSystem>, dir: &Path, config: ManifestConfig) -> Result<Self>;
    pub fn recover(fs: Arc<dyn FileSystem>, dir: &Path, config: ManifestConfig) -> Result<Self>;
    pub fn log_and_apply(&mut self, edit: VersionEdit) -> Result<()>;
    pub fn log_and_apply_batch(&mut self, edits: &[VersionEdit]) -> Result<()>;
    pub fn rotate_manifest(&mut self) -> Result<()>;
    pub fn next_file_number_handle(&self) -> Arc<AtomicU64>;
    pub fn alloc_file_number(&self) -> u64;
    pub fn advance_next_file_number(&self, min_next: u64);
    pub fn alloc_cf_id(&self) -> u32;
    pub fn current_version(&self, cf_id: u32) -> Result<Arc<Version>>;
    pub fn cf_meta(&self, cf_id: u32) -> Option<&ColumnFamilyMeta>;
    pub fn live_column_families(&self) -> Vec<&ColumnFamilyMeta>;
    pub fn min_log_number(&self) -> u64;
    pub fn coldest_cf_for_wal(&self) -> Option<(u32, u64)>;
    pub fn live_file_numbers(&self) -> HashSet<u64>;
    pub fn last_sequence(&self) -> SequenceNumber;
    pub fn manifest_file_number(&self) -> u64;
}
```
