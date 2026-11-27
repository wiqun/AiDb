# SuperVersion 无锁读视图与 MVCC 读路径契约

定义每 `ColumnFamily` 的无锁 `SuperVersion` 原子视图发布机制, 多版本点查折叠语义 (`get`, `get_pinned`, `multi_get`, `key_exists`), `Snapshot` 隔离与双向 `DBIterator` 扫描契约.

## 1. SuperVersion 无锁发布与延迟清理

```mermaid
flowchart LR
  Load["原子加载 ArcSwap SuperVersion"] --> Seq["Acquire 读取 committed_sequence"]
  Seq --> Active["查 active_mem"]
  Active --> Imm["查 imm_mems (新到旧)"]
  Imm --> L0["查 L0 (file_number 降序)"]
  L0 --> L1["二分查 L1..Lmax"]
```

- **不可变 `SuperVersion`**: 聚合 `sv_number`, `cf_id`, `active_mem: Arc<MemTable>`, `imm_mems: Vec<Arc<ImmutableMemTable>>` (新到旧), `version: Arc<Version>`, `pending_compaction_bytes: u64` 与 `cf_options: ColumnFamilyOptions`.
- **零大锁统一可见性**: 默认列族经独立 `default_cf: Arc<ColumnFamilyData>` 直接访问 (绕过 `cfs` 锁); 全部读入口仅需一次 `ArcSwap::load()` 获取 `SuperVersion` 守卫并在 `active_mem.is_empty()` 时跳过活跃表查找, 统一以 `committed_sequence.load(Acquire)` (或 `Snapshot::sequence`) 为可见序列上界, 彻底消除跨锁视图撕裂与读未提交数据风险.
- **延迟文件清理与读缓存驱逐**: 每 CF 维护叶子锁 `live_svs: Mutex<Vec<Weak<SuperVersion>>>` 活跃视图注册表 (`install_super_version_locked` 在 `super_version.store` 前登记 `Weak`, 读路径保持零热锁). `gc_obsolete_files` 遵守 `file_deletions_disabled` (`FileDeletionGuard`), 通过 `collect_all_referenced_files` 升级存活 `Weak` 并顺手裁剪死引用; 仅当文件脱离 `VersionSet::live_file_numbers()`, 不在 `compacting_files` 且无在途 `SuperVersion` 引用时, 在释放 `obsolete_ssts` 锁后再执行 `remove_file`, `reader_cache.evict(file_number)` 与 `table_cache.evict`.
- **`DBIterator` 生命周期**: `DBIterator` 持有 `Arc<DbInner>` 与 `Option<Arc<SuperVersion>>`, 将 `SstReaderCache` 透传给 `LevelConcatIterator`; `Drop` 时先释放 `merge_iter` 与 `sv`, 若 `!is_shutting_down() && has_obsolete_ssts` 则立即触发延迟补扫.

## 2. 多层点查与 MergeOperator 折叠

- 查表顺序严格按从新到旧: `active_mem` -> `imm_mems[0..]` -> `L0` (按 `file_number` 降序且跳过键范围不相交文件) -> `L1..Lmax` (每层按 `largest_user_key >= user_key` 二分定位唯一候选文件).
- **全层操作数顺序保证**: 每层内部或跨层收集 `ValueType::Merge` 操作数时, 必须确保最终传给 `MergeOperator::full_merge(user_key, base, &operands)` 的 `operands` 严格按写入时间**从旧到新**排列.
- **同一 SST 内连续 Merge 处理**: 若 `SSTableReader::get` 返回 `SstLookup::Merge(_)`, 读路径必须在该 SST 上通过 `reader.iter(read_opts)` 从 `(user_key, read_seq, Put)` 向后扫描该键在当前 SST 内的所有可见连续 `Merge`, 直到遇到 `Put`/`Delete`/同范围 `RangeDel` 或切换 `user_key`, 确保非最底层未折叠的多条 `Merge` 一条不漏.
- **`get_pinned` 与 `multi_get`**: `get_pinned` 返回 `PinnableSlice(Bytes)` 避免额外堆拷贝; `multi_get` 复用同一 `SuperVersion` 守卫与 `committed_sequence` 快照批处理多个键, 保证整批读处于同一一致性时间点.

## 3. Snapshot 与双向 DBIterator

- `SnapshotList` 维护活跃快照序列号引用计数 (`BTreeMap<SequenceNumber, usize>`), `Snapshot::drop` 自动释放引用, `active_sequences()` 返回严格升序快照边界供 Compaction 分段.
- `DBIterator` 聚合非空 `active_mem.iter()`, `imm_mems.iter()`, `L0` `SSTableIterator` 与 `L1+` `LevelConcatIterator` 组成 `MergingIterator` (空 `active_mem` 自动跳过, 遍历复用 `scratch_key` / `current_value` 缓冲并零分配解析序列号/类型), 同时将活跃/不可变内存表与各含墓碑 SST 的 `RangeTombstone` 编译为统一 `FragmentedRangeTombstones`.
- 迭代严格过滤 `seq > read_seq`, 被 `RangeTombstone` (`rseq > point_seq`) 或 `Delete` 掩盖的键, 对 `Merge` 键折叠后再呈现, 并强制遵守 `iterate_lower_bound` 与 `iterate_upper_bound`.
