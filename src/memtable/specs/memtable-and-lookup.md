# memtable: 并发内存表, 冻结与多版本点查规约

定义纯 Safe Rust 并发无锁跳表 `MemTable`, 零拷贝冻结视图 `ImmutableMemTable` 以及融合 `Merge` 与 `RangeTombstone` 的多版本点查语义 `MemLookup`. 对应测试见 [memtable-and-lookup-test.md](./memtable-and-lookup-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Write["put / delete / merge / delete_range"] -->|"检验 !frozen & seq"| Skip["SkipMap 并发写入"]
    Write -->|返回增量字节| Caller["上层联动 WriteBufferManager"]
    Lookup["get(user_key, max_seq)"] -->|"has_range_tombstones 门控"| RT["最大覆盖范围墓碑 seq"]
    Lookup -->|"dyn MemKeyLike 零堆定位"| Scan["遍历同 user_key <= max_seq 版本"]
    Scan --> Result["MemLookup (6 态)"]
    Freeze["MemTable::freeze"] -->|"共享 Arc SkipMap & 编译 RangeTombstone"| Imm["ImmutableMemTable"]
```

- **纯安全零堆分配查找**: `MemKey` 持有完整 `InternalKey` 字节 (`Bytes`), 并通过 `dyn MemKeyLike + 'a` Trait Object 实现 `Borrow`, 使 `get` 与 `seek` 可在栈上构造 `MemKeyLookup<'a>` 完成定位, 既遵守 `#![forbid(unsafe_code)]` 又避免点查路径堆分配.
- **单向 DAG 边界**: `memtable` 仅依赖 `common`, 不反向依赖 `cache::WriteBufferManager`; 每次写入返回近似新增字节数 `usize`, 由上层 `db` 同步记账至 `WriteBufferManager`.
- **零拷贝冻结**: `MemTable::freeze` 原子设置 `frozen = true` (拒绝后续写入并返回 `Error::InvalidState`), 与 `ImmutableMemTable` 共享同一 `Arc<SkipMap>` 零数据拷贝, 并将原始 `RangeTombstone` 编译为不可变 `Arc<FragmentedRangeTombstones>`.

## 2. 数据结构与点查语义

### `MemLookup` 六态点查结果

| 变体 | 语义与约束 |
| :--- | :--- |
| `Value(Bytes)` | 最新可见记录为有效 `Put` (且未被更新的 `RangeTombstone` 覆盖) |
| `Deleted` | 最新可见记录为点删除 `Delete` 或被更高序列 `RangeTombstone` 覆盖 |
| `MergeWithBase { base, operands }` | 存在旧基底 `Put` 及之后的增量 `Merge` 链 (`operands` 按写入时间**从旧到新**排列) |
| `MergeWithDeletion { operands }` | 最新非 `Merge` 记录为 `Delete` 或被 `RangeTombstone` 截断, 之上存在更新的 `Merge` 链 |
| `MergePartial { operands }` | 本表内未见基底 `Put`/`Delete`, 仅存在 `Merge` 链 (需继续向下层 `ImmutableMemTable`/`SSTable` 检索) |
| `NotFound` | 本表内既无可见点操作也无覆盖该键的 `RangeTombstone` |

### `MemTableStats`

| 字段 | 类型 | 说明 |
| :--- | :--- | :--- |
| `entry_count` | `u64` | 已写入的点操作总数 (含 `Put`/`Delete`/`Merge`) |
| `range_tombstone_count` | `u64` | 已写入的 `RangeTombstone` 数量 |
| `approximate_memory_bytes` | `usize` | 当前内存表近似字节占用 |
| `min_seq` | `SequenceNumber` | 本表已写入的最小序列号 (`0` 表示空表) |
| `max_seq` | `SequenceNumber` | 本表已写入的最大序列号 (`0` 表示空表) |

## 3. 接口定义与行为约定

```rust
impl MemTable {
    pub fn new(id: u64, log_number: u64) -> Self;
    pub fn id(&self) -> u64;
    pub fn log_number(&self) -> u64;
    pub fn put(&self, key: &[u8], value: &[u8], seq: SequenceNumber) -> Result<usize>;
    pub fn put_bytes(&self, key: &[u8], value: Bytes, seq: SequenceNumber) -> Result<usize>;
    pub fn delete(&self, key: &[u8], seq: SequenceNumber) -> Result<usize>;
    pub fn merge(&self, key: &[u8], operand: &[u8], seq: SequenceNumber) -> Result<usize>;
    pub fn merge_bytes(&self, key: &[u8], operand: Bytes, seq: SequenceNumber) -> Result<usize>;
    pub fn delete_range(&self, start: &[u8], end: &[u8], seq: SequenceNumber) -> Result<usize>;
    pub fn apply_batch<'a, I>(&self, first_seq: SequenceNumber, op_count: usize, ops: I) -> Result<usize>
    where
        I: IntoIterator<Item = MemBatchOp<'a>>;
    pub fn get(&self, user_key: &[u8], max_seq: SequenceNumber) -> MemLookup;
    pub fn is_frozen(&self) -> bool;
    pub fn freeze(&self) -> ImmutableMemTable;
    pub fn iter(&self) -> MemTableIterator;
    pub fn stats(&self) -> MemTableStats;
    pub fn approximate_memory_usage(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}

impl ImmutableMemTable {
    pub fn id(&self) -> u64;
    pub fn log_number(&self) -> u64;
    pub fn get(&self, user_key: &[u8], max_seq: SequenceNumber) -> MemLookup;
    pub fn iter(&self) -> MemTableIterator;
    pub fn fragmented_range_tombstones(&self) -> Arc<FragmentedRangeTombstones>;
    pub fn raw_range_tombstones(&self) -> Vec<RangeTombstone>;
    pub fn stats(&self) -> MemTableStats;
    pub fn approximate_memory_usage(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

- **写入校验**: `seq` 必须满足 `1 <= seq < SEQUENCE_LIMIT` (否则返回 `Error::InvalidState`); `frozen == true` 时所有写入返回 `Error::InvalidState`; `delete_range` 当 `start >= end` 时视为无效空区间忽略并返回 `Ok(0)`.
