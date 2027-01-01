# db: SuperVersion 无锁读视图与 MVCC 读路径规约

定义每 `ColumnFamily` 的无锁 `SuperVersion` 原子视图发布机制, 多版本点查折叠语义 (`get`, `get_pinned`, `multi_get`, `key_exists`), `Snapshot` 隔离与双向 `DBIterator` 扫描契约. 对应测试见 [superversion-and-read-path-test.md](./superversion-and-read-path-test.md).

## 1. SuperVersion 无锁发布与延迟清理

```mermaid
flowchart LR
  Load["无锁原子加载 SuperVersion"] --> Seq["Acquire 读取 committed_sequence"]
  Seq --> Active["查活跃 MemTable"]
  Active --> Imm["查不可变 MemTable 链 (新到旧)"]
  Imm --> L0["查 L0 (file_number 降序)"]
  L0 --> L1["二分查 L1..Lmax"]
```

- **不可变 `SuperVersion`**: 聚合版本序号, 所属列族标识, 活跃 `MemTable`, 不可变 `MemTable` 列表 (从新到旧), 当前 `Arc<Version>`, 平铺直索引 `LevelReaderTable` (按层级与槽位 O(1) 定位预打开的 `Arc<SSTableReader>`), 待压实估算字节以及 `ColumnFamilyOptions`.
- **零大锁统一可见性**: 默认列族直通访问且非默认 `ColumnFamily` 通过无锁快照列族表定位; 全部读入口仅需一次无锁原子加载获取 `SuperVersion` 守卫并在活跃 `MemTable` 为空时跳过活跃表查找, 统一以已提交序列号 (或 `Snapshot` 序列号) 为可见上界, 彻底消除跨锁视图撕裂与读未提交数据风险.
- **延迟文件清理与读缓存驱逐**: 每 CF 维护在途存活 `SuperVersion` 弱引用追踪 (`SuperVersion` 安装前登记弱引用, 读路径保持零热锁). 文件回收遵守文件删除保护窗口, 升级存活弱引用汇总引用文件并裁剪失效引用; 仅当文件脱离 `VersionSet::live_file_numbers()`, 不在压实集合且无在途 `SuperVersion` 引用时, 在锁外执行物理删除并驱逐 `SstReaderCache` 与 `TableCache`.
- **`DBIterator` 生命周期**: `DBIterator` 持有 `SuperVersion` 与 `SstReaderCache` 透传给 `LevelConcatIterator`; `Drop` 时先释放内部归并迭代器与 `SuperVersion`, 若非关闭态且存在待清理过时 SST, 立即触发延迟补扫回收.

## 2. 多层点查与 MergeOperator 折叠

- 查表顺序严格按从新到旧: 活跃 `MemTable` -> 不可变 `MemTable` 链 (从新到旧) -> `L0` (通过 `LevelReaderTable` 直索引按 `file_number` 降序访问并跳过键范围/单前缀 `PrefixBloom` 不相交文件) -> `L1..Lmax` (每层按 `largest_user_key >= user_key` 二分定位首个候选文件并经 `LevelReaderTable` O(1) 读取, 当相邻文件因半开 `RangeTombstone` 上界哨兵重合导致 `smallest_user_key <= user_key` 仍成立时向后步进扫描); 各层 `MemTable` 启用 Whole-Key Bloom 时在进入跳表前单缓存行短路, 未命中处被范围墓碑覆盖时仍返回 `Deleted`.
- **全层操作数顺序保证**: 每层内部或跨层收集 `ValueType::Merge` 操作数时, 必须确保最终传给 `MergeOperator::full_merge(user_key, base, &operands)` 的 `operands` 严格按写入时间**从旧到新**排列.
- **同一 SST 内连续 Merge 处理**: `SSTableReader::get` 遇到 `Merge` 时在单表内部连续收集可见 `MergeOperand` 并直接返回与 `MemLookup` 同构的六态 `SstLookup` (`MergeWithBase` / `MergeWithDeletion` / `MergePartial`), 上层读路径无需二次查 `SstReaderCache` 重扫.
- **`get_pinned` 与 `multi_get`**: `get_pinned` 返回 `PinnableSlice` 避免额外堆拷贝; `multi_get` 复用同一 `SuperVersion` 守卫与已提交序列号快照批处理多个键, 保证整批读处于同一一致性时间点.
- **`multi_get_pinned_cf` 批量缺块读取**: 多键 (`keys.len() > 1`) 路径为每个键维护 `BatchedLookupCursor`, 首次按 `SuperVersion` 从新到旧推进 `MemTable`/`ImmutableMemTable`/`L0`/`L1+` 查表; `MemTable` 命中, Bloom/索引未命中或 `BlockCache` 命中即时完成; `BlockCache` 未命中时把已定位的 `SstPreparedPoint` 保存到游标并把 SST 数据块请求登记到批次 (`(file_number, offset, size)` 去重), 整轮结束后通过 `FileSystem::read_multi_at` 跨文件一次提交; 批量读回后游标跳过记忆层与更早候选, 直接从原 SST 候选以保存计划调用 `get_batched_prepared` 跳过 Bloom/Index 重扫继续解析, 仅当结果仍需查更旧层时步进到下一候选; 单表 `Merge` 链跨块时复用同一延迟机制. 批量读取仍逐块校验长度, 先验 CRC32C 再解压, 并遵循 `ReadOptions::fill_cache`/`verify_checksums` 与原有 `BlockCache` 语义; 单项读取失败隔离记录于批次结果, 其余键仍完成解析, 最终按原始键顺序返回首个错误, 成功键顺序与返回值不变. 空键集或单键走原同步无锁路径避免额外批次开销.

## 3. Snapshot 与双向 DBIterator

- 引擎维护活跃 `Snapshot` 序列号追踪结构 `SnapshotList`: 常规路径为 `256` 个 64B 缓存行对齐原子槽位, `acquire` 循环轮转 `CAS 0 -> seq + 1` 无锁占槽并返回释放令牌, `Snapshot::drop` 校验后 `CAS` 清零立即清理, `Clone` 分配独立槽位; 超出槽位容量时回退受互斥保护的溢出计数表并在释放归零时删除; `active_sequences()` 一次汇总槽位与溢出键后排序去重返回严格升序列表, `active_count()` 统计活跃引用总数; Flush 与 Compaction 启动时一次性采集该列表用于分段隔离 (并发新建/释放快照按其 0/1 生命周期保守保留或淘汰版本, 无 ABA 与泄漏).
- `DBIterator` 聚合非空活跃 `MemTable`, 不可变 `MemTable` 链, `L0` `SSTableIterator` 与 `L1+` `LevelConcatIterator` 组成 `MergingIterator` (空活跃 `MemTable` 自动跳过, 构造阶段按 `iterate_lower_bound` 与 `iterate_upper_bound` 对 `L0` 与 `L1+` `SSTable` 执行键区间裁剪并按同前缀 `PrefixBloom` 跳过无关文件, 前向扫描热路径支持值切片零拷贝借用并零分配解析序列号与类型), 同时将活跃/不可变内存表与各含墓碑 SST 的 `RangeTombstone` 编译为统一 `FragmentedRangeTombstones`.
- 迭代严格过滤 `seq > read_seq`, 被 `RangeTombstone` (`rseq > point_seq`) 或 `Delete` 掩盖的键, 对 `Merge` 键折叠后再呈现, 并强制遵守 `iterate_lower_bound` 与 `iterate_upper_bound`.
