# manifest: 多列族版本模型与增量编辑规约

定义多 `ColumnFamily` 层级元数据 (`FileMetaData`, `Version`, `ColumnFamilyMeta`) 与自描述二进制 TLV 格式的 `VersionEdit`. 对应测试见 [version-and-edit-test.md](./version-and-edit-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Edits["多个并发 VersionEdit"] -->|"merge_from 合并"| Batch["单批 VersionEdit"]
    Batch -->|encode| Bytes["TLV 二进制载荷"]
    Batch -->|"apply_edits 零键拷贝"| Ver["新不可变 Arc Version"]
    Ver -->|"L0 按 file_number 降序"| L0["最新 L0 在前"]
    Ver -->|"L1+ 按 smallest_user_key 升序"| L1["有序不重叠层级"]
```

- **默认列族内置**: `DEFAULT_CF_ID = 0`, `DEFAULT_CF_NAME = "default"` 为不可删除内置列族.
- **零拷贝版本演进**: `Version::apply_edits` 克隆外层 `Arc<FileMetaData>` 指针, 未受影响的 `SSTable` 元数据与键值范围切片零内存拷贝.
- **层排序不变量**:
  - `L0` 层按 `file_number` **降序**排列 (最新文件排最前, 匹配读路径顺序扫描);
  - `L1+` 层按 `smallest_user_key` 字节序**升序**排列 (同层不重叠, 匹配读路径二分定位).

## 2. 数据结构与编码格式

### `FileMetaData` 与 `ColumnFamilyMeta`

| 结构 | 核心字段 | 说明与约束 |
| :--- | :--- | :--- |
| `FileMetaData` | `file_number: u64`, `file_size: u64`, `smallest_key: Bytes`, `largest_key: Bytes`, `num_entries: u64`, `num_deletions: u64`, `num_range_deletions: u64`, `num_merge_operands: u64`, `creation_time_secs: u64`, `global_seqno: SequenceNumber`, `has_range_tombstones: bool` | `smallest_key`/`largest_key` 为 `InternalKey`; 提供 `smallest_user_key()`, `largest_user_key()`, `tombstone_ratio() -> f64` |
| `ColumnFamilyMeta` | `id: u32`, `name: String`, `max_levels: usize`, `log_number: u64`, `flushed_seq: SequenceNumber`, `dropped: bool`, `version: Arc<Version>` | 单列族元数据快照与当前活跃层级视图 |

### `VersionEdit` TLV 二进制布局

每条 `VersionEdit` 由连续的 `[tag: u8 (1B)][payload...]` 序列组成 (`Tag = 0` 保留非法):

| Tag | 变体语义 | 编码载荷布局 |
| :---: | :--- | :--- |
| `1` | `NextFileNumber` | `next_file_number: varint64` |
| `2` | `LastSequence` | `last_sequence: varint64` (须 `< SEQUENCE_LIMIT`) |
| `3` | `PrevLogNumber` | `prev_log_number: varint64` |
| `4` | `ColumnFamilyLogNumber` | `cf_id: varint32` + `log_number: varint64` |
| `5` | `CreateColumnFamily` | `cf_id: varint32` + `max_levels: varint32` + `name_len: varint32` + `name (UTF-8)` |
| `6` | `DropColumnFamily` | `cf_id: varint32` |
| `7` | `AddFile` | `cf_id: varint32` + `level: varint32` + `FileMetaData` 全字段 (`varint` + 长度前缀键) |
| `8` | `DeleteFile` | `cf_id: varint32` + `level: varint32` + `file_number: varint64` |
| `9` | `ColumnFamilyFlushedSeq` | `cf_id: varint32` + `flushed_seq: varint64` (须 `< SEQUENCE_LIMIT`) |

## 3. 接口定义与行为约定

```rust
pub const DEFAULT_CF_ID: u32 = 0;
pub const DEFAULT_CF_NAME: &str = "default";

impl FileMetaData {
    pub fn smallest_user_key(&self) -> &[u8];
    pub fn largest_user_key(&self) -> &[u8];
    pub fn tombstone_ratio(&self) -> f64;
}

impl Version {
    pub fn new(max_levels: usize) -> Self;
    pub fn max_levels(&self) -> usize;
    pub fn level(&self, level: usize) -> &[Arc<FileMetaData>];
    pub fn apply_edits(
        &self,
        adds: &[(usize, Arc<FileMetaData>)],
        deletes: &[(usize, u64)],
    ) -> Result<Self>;
    pub fn num_files(&self) -> usize;
    pub fn total_size(&self) -> u64;
    pub fn contains_file(&self, file_number: u64) -> bool;
}

impl VersionEdit {
    pub fn encode(&self) -> Result<Vec<u8>>;
    pub fn decode(data: &[u8]) -> Result<Self>;
    pub fn merge_from(&mut self, other: &Self);
}
```

- **边界与异常约定**:
  - `decode` 遇到未知 Tag, 截断 Varint/切片, 非法 UTF-8 列族名或 `last_sequence >= SEQUENCE_LIMIT` / `global_seqno >= SEQUENCE_LIMIT` / `flushed_seq >= SEQUENCE_LIMIT` 时一律返回 `Error::Corruption` (`encode` 越界返回 `Error::InvalidState`);
  - `Version::apply_edits` 遇到 `level >= max_levels` 时返回 `Error::InvalidArgument`.
