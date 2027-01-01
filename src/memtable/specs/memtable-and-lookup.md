# memtable: 并发内存表, 冻结与多版本点查规约

定义纯 Safe Rust 并发无锁有序内存表 `MemTable`, 零拷贝冻结视图 `ImmutableMemTable` 以及融合 `Merge` 与 `RangeTombstone` 的多版本点查语义 `MemLookup`. 对应测试见 [memtable-and-lookup-test.md](./memtable-and-lookup-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Write["put / delete / merge / delete_range"] -->|"检验 !frozen & seq"| Bloom["Whole-Key Bloom 置位 (按 CF 可选)"]
    Bloom -->|"先于索引发布"| Store["并发无锁有序索引写入"]
    Write -->|返回增量字节| Caller["上层联动 WriteBufferManager (含 Bloom)"]
    Lookup["get(user_key, max_seq)"] -->|"范围墓碑快路径门控"| RT["最大覆盖范围墓碑 seq"]
    Lookup -->|"Bloom 拒绝短路"| Miss["返回 Deleted/NotFound"]
    Lookup -->|"Bloom 放行或未启用"| Scan["栈上零堆分配遍历同 user_key <= max_seq 版本"]
    Scan --> Result["MemLookup (6 态)"]
    Freeze["MemTable::freeze"] -->|"零拷贝共享底层索引与 Bloom & 编译 RangeTombstone"| Imm["ImmutableMemTable"]
```

- **纯安全零堆分配查找**: 内部按 `InternalKey` 字节序组织并发有序索引, 支持在栈上零堆分配完成点查与 `seek` 定位, 同时严格遵守 `#![forbid(unsafe_code)]`.
- **单向 DAG 边界**: `memtable` 仅依赖 `common`, 不反向依赖 `cache::WriteBufferManager`; 每次写入返回近似新增字节数 `usize`, 由上层 `db` 同步记账至 `WriteBufferManager`.
- **零拷贝冻结**: `MemTable::freeze` 原子标记冻结 (拒绝后续写入并返回 `Error::InvalidState`), 与 `ImmutableMemTable` 共享底层并发索引与 Bloom 实现零数据拷贝, 并将原始 `RangeTombstone` 编译为不可变 `Arc<FragmentedRangeTombstones>`.
- **按 CF 可配轻量 Whole-Key Bloom**: `ColumnFamilyOptions::memtable_bloom_ratio` 默认 `0.0` (完全零分配), 启用时按 `write_buffer_size * ratio` (向上取整至 8B 字) 惰性分配单 `u64` 分块 Atomic 位图; 每个键通过 5 位探测映射到单个 `u64` 字 (所有位落在同一缓存行), 先以 `Release` 置位再插入跳表, 点查以 `Acquire` 读取, 命中拒绝时短路跳表; 空表/未启用或未分配时自动回退跳表, `Delete`/`Merge` 同样置位避免遮蔽丢失, 被 `RangeTombstone` 覆盖的 Bloom 拒绝键仍返回 `Deleted`; 位图堆字节计入 `approximate_memory_usage`/`stats`/`bloom_memory_bytes()` 并由上层计入 `WriteBufferManager` 账本, 冻结后随不可变表保留直至 Flush 释放.

## 2. 数据结构与点查语义

### `MemLookup` (`PointLookup`) 六态点查结果

| 变体 | 语义与约束 |
| :--- | :--- |
| `Found(Bytes)` | 最新可见记录为有效 `Put` (且未被更新的 `RangeTombstone` 覆盖) |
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
    pub fn new_with_bloom(id: u64, log_number: u64, bloom_ratio: f64, write_buffer_size: usize) -> Self;
    pub fn bloom_memory_bytes(&self) -> usize;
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
    pub fn freeze(&self) -> ImmutableMemTable;
    pub fn iter(&self) -> MemTableIterator;
    pub fn stats(&self) -> MemTableStats;
}

impl ImmutableMemTable {
    pub fn get(&self, user_key: &[u8], max_seq: SequenceNumber) -> MemLookup;
    pub fn bloom_memory_bytes(&self) -> usize;
    pub fn iter(&self) -> MemTableIterator;
    pub fn fragmented_range_tombstones(&self) -> Arc<FragmentedRangeTombstones>;
    pub fn raw_range_tombstones(&self) -> Vec<RangeTombstone>;
    pub fn stats(&self) -> MemTableStats;
}
```

- **写入校验**: `seq` 必须满足 `1 <= seq < SEQUENCE_LIMIT` (否则返回 `Error::InvalidState`); `frozen == true` 时所有写入返回 `Error::InvalidState`; `delete_range` 当 `start >= end` 时视为无效空区间忽略并返回 `Ok(0)`.
