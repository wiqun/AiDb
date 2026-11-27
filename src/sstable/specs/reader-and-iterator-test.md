# SSTable 读取与双向迭代器白盒测试计划

针对 [reader-and-iterator.md](./reader-and-iterator.md) 的多版本点查, Bloom 过滤, `RangeDel` 覆盖, `BlockCache`/`TableCache` 协同, `global_seqno` 映射及 `FaultFs` 故障传播建立白盒验证.

## 1. 点查语义与 RangeDel 覆盖测试

- `reader_get_snapshot_visibility_and_lookup_states`: 写入同一 `user_key` 的多版本 (`Put` @ 10, `Delete` @ 20, `Merge` @ 30, `Put` @ 40), 验证 `read_seq = 5` 返回 `NotFound`, `10` 返回 `Found`, `20` 返回 `Deleted`, `30` 返回 `Merge`, `40` 返回 `Found`.
- `reader_get_respects_range_tombstone`: 写入点键 `("k", seq=10)` 与 `("k", seq=30)`, 同时写入覆盖 `["a", "z")` @ `seq=20` 的 `RangeTombstone`; 验证 `read_seq=15` 返回 `Found`, `read_seq=25` 返回 `Deleted`, `read_seq=35` 返回 `Found`.
- `reader_bloom_filter_skips_missing_keys`: 插入 500 个 key 并打开带 `Statistics` 与 `Bloom` 的 `SSTableReader`; 查询 200 个不存在的 key, 验证 `stats.bloom_useful` 显著大于 0.

## 2. 缓存交互与 global_seqno 测试

- `reader_cache_fill_and_pin_behavior`: 挂载 `BlockCache` 与 `TableCache`, 分别使用 `fill_cache = true` 与 `fill_cache = false` 读取不同块; 验证 `fill_cache = true` 后缓存命中数提升且 `Index`/`Filter` 保持高优 pin, `fill_cache = false` 不写入 `DataBlock` 到缓存.
- `reader_global_seqno_mapping_in_get_and_iter`: 对 `SstFileWriter` 生成的 `seq = 0` 文件以 `global_seqno = Some(777)` 打开, 验证点查 `read_seq = 500` 返回 `NotFound`, `read_seq = 777` 返回 `Found`; 遍历 `SSTableIterator` 返回的所有条目序列号均为 `777`.
- `reader_cache_hits_evicts_and_bounds_capacity`: 验证 `SstReaderCache` 重复读取命中同一 `Arc<SSTableReader>` (避免重开), `evict` 精准驱逐过期文件, 以及超容量时触发有界淘汰.

## 3. 双向迭代器与故障注入测试

- `iterator_bidirectional_multi_block_traversal`: 构造跨越至少 5 个 `DataBlock` 的有序数据集, 验证 `seek_to_first` + 全程 `next`, `seek_to_last` + 全程 `prev`, 随机 `seek(target)` 后交替 `next`/`prev`, 以及 `seek_for_prev(target)` 均与预期序列完全一致.
- `reader_and_iterator_fault_fs_propagation`: 使用 `FaultFs` 在打开后注入块读取 I/O 失败, 或篡改文件中间 DataBlock 字节引发 CRC 错误, 验证 `SSTableReader::get` 直接返回 `Err(...)`, `SSTableIterator` 置 `valid() == false` 且 `status()` 返回非 `Ok` 错误.
- `iterator_sequential_readahead_and_fault_fallback`: 验证多块大文件前向顺序扫描触发 `SeqReadahead` 后数据完整正确, 且后半段注入 `FaultFs::InjectReadCorruption` 时前半段正常产出, 扫至损坏块准确返回 `Error::Corruption`.
