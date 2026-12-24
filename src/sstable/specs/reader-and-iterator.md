# sstable: 读取与双向迭代器规约

定义 `SSTableReader` 的并发安全点查, 元数据块常驻缓存 (`BlockPriority::High` + `PinGuard`), `global_seqno` 透明序列映射以及 `'static` 生命周期的双向 `SSTableIterator`. 对应测试见 [reader-and-iterator-test.md](./reader-and-iterator-test.md).

## 1. SSTableReader 打开与缓存策略

- `SSTableOpenOptions`:
  - `file_number: u64`: SST 文件编号 (作为 `CacheKey` 与 `TableCacheKey` 标识).
  - `block_cache: Option<Arc<BlockCache>>`, `block_cache_namespace: u64`.
  - `table_cache: Option<Arc<TableCache>>`, `table_cache_namespace: u64`.
  - `filter_policy: Option<Arc<dyn FilterPolicy>>`.
  - `verify_checksums: bool` (默认 `true`): 打开时是否校验 Footer, MetaIndex, Index 与 Meta 块.
  - `global_seqno: Option<SequenceNumber>`: 若设置且非 `None`, 对文件内原本 `seq == 0` 的条目 (如外部导入 SST) 统一映射为该 `global_seqno`.
  - `statistics: Option<Arc<Statistics>>`: 统计块查找, 布隆过滤命中/假阳性指标.
- **文件句柄与缓存接入**:
  - 若配置 `table_cache`, 通过 `TableCache::get_or_open` 获取 `Arc<dyn RandomAccessFile>`; 否则直接通过 `fs.open_random_access(path)` 打开.
  - 打开阶段加载并解析 `Footer`, `MetaIndexBlock`, `IndexBlock`, 可选 `Filter` 块, `RangeTombstone` 块与 `SstProperties`.
  - `IndexBlock` 与 `Filter` (`filter.*` / `prefix_filter.*`) 块优先通过 `BlockCache::get_pinned` / `insert_pinned(..., BlockPriority::High)` 常驻缓存并持有 `PinGuard`, 避免高频点查反复解码索引和布隆过滤器; `SSTableReader` 根据 `SstProperties.filter_policy_name` 自动兼容解码 `aidb.BlockedBloom` 与 `aidb.BlockedBloom2`.
  - `DataBlock` 在 `ReadOptions::fill_cache = true` 时按 `BlockPriority::Data` 通过 `get_parsed` / `insert_parsed` 缓存已解析的 `Arc<Block>` 视图; `fill_cache = false` (如 Compaction 顺序扫) 绕过 `BlockCache` 写入, 防止污染热缓存.
- **批量点查与预读数据块读取**: `SSTableReader::get_batched` 返回 `Ready(SstLookup)` 或携带已定位 `SstPreparedPoint`(数据块句柄, `target_packed`, `range_del_seq`) 的 `NeedsRead`; `BlockCache` 命中时直接解析, 缺失时只把 `BlockHandle` 与目标文件身份登记到 `DataBlockReadBatch`; 调用方以 `FileSystem::read_multi_at` 统一提交一轮跨文件 `ReadSpan`, 逐项按 `BlockHandle` 长度检查后通过 `decode_raw_block_owned` 先验 CRC32C 再解压 (`CompressionType::None` 复用已读 `Bytes` 缓冲) 并构造 `Block`, 按 `fill_cache` 语义回填已解析 `Arc<Block>`. 批量读回后调用方以保存的计划调用 `SSTableReader::get_batched_prepared`, 跳过 Bloom/Index 重扫并优先消费批次已解码结果或 `BlockCache` 命中; 游标续算直接定位已加载的 `LevelReaderTable` 槽位, 不回退完整多层遍历. 相同块在单批内去重; 单表 `Merge` 链沿多块收集时遇到缺块同样延迟到下一轮, 保持操作数从旧到新顺序与假阳性统计; 同步 `get` 路径保持原有逐块读取.
- **`SstReaderCache` 无锁读缓存**:
  - 提供 16 分片, 读路径无锁的并发 `SSTableReader` 缓存 (`new(max_open_files)`, `get_or_open`, `get_or_open_with`, `evict(file_number)`).
  - 读热路径完全无互斥锁竞争并直接复用已解析的 `Footer`, `IndexBlock`, `Filter` 与 `RangeTombstone`; 仅缓存未命中时按分片锁打开并按有界容量淘汰.

## 2. SstLookup 六态语义与点查路径

`SstLookup` 定义与 `MemLookup` 同构的单 `SSTable` 点查六态返回语义 (`operands` 按写入从旧到新排列):
- `Found(Bytes)`: 命中 `ValueType::Put`.
- `Deleted`: 命中 `ValueType::Delete` 或被 `RangeTombstone` 覆盖.
- `MergeWithBase { base, operands }`: 命中 `Merge` 链并触达同表基底 `Put`.
- `MergeWithDeletion { operands }`: 命中 `Merge` 链并被同表点删除或 `RangeTombstone` 截断.
- `MergePartial { operands }`: 命中 `Merge` 链至表尾仍无基底, 需继续向更旧层查找.
- `NotFound`: Index 未覆盖, Bloom Filter 拒绝, 或所有候选版本 `seq > read_seq` 均不可见.

点查 `get(&self, read_opts: &ReadOptions, user_key: &[u8], read_seq: SequenceNumber) -> Result<SstLookup>` 流程:

```mermaid
flowchart TD
  Start["get(user_key, read_seq)"] --> RDel["计算覆盖区间墓碑 range_del_seq"]
  RDel --> Bloom{"Filter 块存在且拒绝?"}
  Bloom -->|拒绝| Short["依 range_del_seq 返回 Deleted 或 NotFound"]
  Bloom -->|放行或无 Filter| Idx["IndexBlock 二分查找 DataBlock"]
  Idx -->|越界| Short
  Idx -->|命中句柄| Block["经 BlockCache 按需读取 DataBlock"]
  Block --> Cmp{"点键 k.seq > range_del_seq?"}
  Cmp -->|是| Hit["Put->Found / Delete->Deleted / Merge->完整单表 Merge 链"]
  Cmp -->|否或未找到| Short
```

1. `SSTableReader::open` 加载 `RangeTombstone` 元数据块时一次性将 `sequence == 0` 归一化为 `global_seqno`; 点查直接调用 `FragmentedRangeTombstones::max_covering_seq(user_key, read_seq)` 计算 `range_del_seq`.
2. 若存在 `Filter` 块, 优先调用 `filter_policy.key_may_match(user_key, filter)` 检查; 若返回 `false`, 增加 `bloom_useful` 统计并结合 `range_del_seq` 直接返回 `Deleted` 或 `NotFound` (跳过 `IndexBlock` 二分与 `DataBlock` 读取).
3. 在 `IndexBlock` 零分配二分查找第一个 `separator >= (user_key, read_seq, ValueType::Put)` (`ValueType::Put = K_TYPE_SEEK = 0`); 若越界且无有效 `range_del_seq`, 直接返回 `Ok(SstLookup::NotFound)`.
4. 读取目标 `DataBlock` 并定位到 `target = (user_key, read_seq, ValueType::Put)`, 直接零拷贝切分 `block.data.slice(...)` 返回值; 若首个匹配点键 `k.user_key == user_key` 且 `k.seq > range_del_seq`:
   - `Put` -> `Found(val)`; `Delete` -> `Deleted`; `Merge` -> 继续沿 `IndexBlock` / `DataBlock` 收集当前表内连续 `MergeOperand` 直到基底 `Put`, 截断删除/`RangeTombstone` 或表尾.
   - 若点键不存在或 `k.seq < range_del_seq`, 若 `range_del_seq.is_some()` 返回 `Deleted`, 否则 `NotFound` (若经过了 Bloom 放行则计入 `bloom_false_positive`).

## 3. 双向 SSTableIterator

- `SSTableIterator` 实现 `crate::common::InternalIterator`, 拥有 `Arc<SSTableReader>` 与当前 `DataBlock` 迭代器, 无借用生命周期 (`'static`).
- 支持 `seek_to_first`, `seek_to_last`, `seek(target)`, `seek_for_prev(target)`, `next`, `prev`, `valid`, `key`, `value`, `status`.
- 关键语义:
  - 跨块前进 (`next`) 与后退 (`prev`) 时自动切换 `IndexBlock` 游标并加载相邻 `DataBlock`; 连续前向顺序跨块未命中 `BlockCache` 达 `2` 次时按 `8 KiB -> 256 KiB` 自适应字节预算从 `IndexBlock` 收集当前及后续最多 `64` 个 `BlockHandle`, 以 `RandomAccessFile::read_multi_at` 一次提交多块读取并缓存原始块字节, 消费时逐块先验 CRC32C 再解压与按 `fill_cache` 回填; 非顺序定位 (`seek`/`prev`/`seek_to_last`/`seek_for_prev`) 重置计数并清空预读窗口, 预读请求缺失或 I/O 失败时回退精确单块读, 损坏块仍返回 `Error::Corruption`; 压实输入 (`fill_cache = false`) 复用同一预读路径且不写回 `BlockCache`;
  - 当 `global_seqno = Some(seq)` 时, `key()` 对原始 `seq == 0` 的条目透明替换其末尾 8B tag 中的序列号为 `seq` 并保持 `ValueType` 不变;
  - 遵循 `ReadOptions::verify_checksums` 与 `ReadOptions::fill_cache`;
  - 任何 I/O 或 CRC 校验错误都会使迭代器进入无效状态 (`valid() == false`), 并通过 `status() -> Result<()>` 向上层暴露完整错误.
