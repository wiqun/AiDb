# sstable: 格式与块级存储规约

定义 `sstable` 的物理文件布局, 统一 5B Trailer 与按层压缩策略, 前缀压缩 `DataBlock` (含可选块内 Hash Index), 最短分隔键 `IndexBlock`, 64B Cache-line `BlockedBloomFilterPolicy`, `RangeTombstone` 与 `SstProperties` 元数据编码. 对应测试见 [format-and-block-test.md](./format-and-block-test.md).

## 1. 文件物理布局与 48B Footer

SST 文件自低偏移向高偏移依次布局为:

```mermaid
flowchart LR
  Data["Data Blocks"] --> Meta["Meta Blocks (Filter / RangeTombstone / Properties)"]
  Meta --> MetaIdx["MetaIndex Block"]
  MetaIdx --> Index["Index Block"]
  Index --> Footer["48B Footer (Magic + CRC32C)"]
```

- `BlockHandle { offset: u64, size: u64 }`: 仅记录逻辑块载荷长度 `size`, 不包含块尾 5B Trailer; 物理占用的总字节数为 `size + 5`. 编解码采用 `varint64(offset) + varint64(size)`.
- `Footer` (固定 48 字节, `FOOTER_ENCODED_LENGTH = 48`):
  - `[0..36]`: 连续编码 `metaindex_handle` 与 `index_handle` (`BlockHandle` varint 编码) 及其 zero-padding (`36B`, 足够容纳两个最大 20B varint 句柄);
  - `[36..40]`: `masked_crc32c(&buf[0..36])` (4B little-endian);
  - `[40..48]`: 8B Magic `b"AIDBSST1"` (`0x3154_5353_4244_4941` LE).
  - 读取校验顺序: 确认文件长度 `>= 48`, 校验末尾 8B Magic, 校验 `[36..40]` CRC32C, 再解码两个 `BlockHandle`.

## 2. 统一 5B Trailer 与块级压缩

所有物理块 (`DataBlock`, `MetaBlock`, `MetaIndexBlock`, `IndexBlock`) 共享同一套 5B Trailer 格式:
- 物理布局: `[compressed_payload: N bytes][compression_type: 1 byte][masked_crc32c: 4 bytes LE]`.
- CRC32C 计算范围覆盖 `compressed_payload` 与 `compression_type` 共 `N + 1` 字节, 并使用 `masked_crc32c` 掩码存储.
- **先验校验再解压**: 读取块时若 `verify_checksums = true`, 必须先计算 `compressed_payload + compression_type` 的 CRC32C 并比对 Trailer; 校验失败直接返回 `Error::Corruption`, 严禁把损坏字节送入解压器.
- **已读 `Bytes` 块帧零拷贝解码**: `decode_raw_block_owned` 对已读入 `Bytes` 块帧执行同等长度, CRC32C 与压缩类型检查; `CompressionType::None` 载荷通过 `Bytes::slice` 复用原缓冲不再拷贝, 压缩载荷按既有解压路径生成新 `Bytes`, 与 `decode_raw_block` 语义一致.
- 压缩算法映射 (`CompressionType`):
  - `None (0)`: 原样存储.
  - `Lz4 (1)`: 使用 `lz4_flex::block::compress_prepend_size` / `decompress_size_prepended`.
  - `Snappy (2)`: 使用 `snap::raw::Encoder` / `Decoder`.
  - `Zstd (3)`: 仅在启用 `zstd` feature 时可用; 未启用时 `CompressionType::validate_supported()` 或读写路径返回 `Error::InvalidArgument`. 编解码通过线程局部惰性复用的 `zstd::bulk::Compressor` / `Decompressor` 完成, 压缩输出复用调用方 `compress_buf`; 解压优先读取帧头 content size 后一次 `try_reserve_exact` 并调用 `decompress_to_buffer`, 避免 `zstd::stream::decode_all` 每块分配 `128 KiB BufReader` 与流式输出增长; 缺少 content size 的兼容帧回退至 `Decoder::with_buffer` 路径, 帧头异常或超大 content size 返回 `Error::Corruption` 或 `Error::InvalidArgument`, 磁盘块格式与压缩字节兼容性保持不变.
- 压缩回退策略: 若配置了压缩算法但压缩后字节长度 `>= raw_payload.len()`, 构建阶段自动回退为 `CompressionType::None` 存储, 并在 Trailer 写入 `0`.

## 3. DataBlock 前缀压缩与可选块内 Hash Index

- **条目编码**: 每条 KV 对编码为 `[shared: varint32][non_shared: varint32][val_len: varint32][key_delta][value]`.
- **Restart Points**:
  - 每隔 `restart_interval` 条记录写入一个完整 `shared = 0` 条目并记录其块内字节偏移 `u32` (LE).
  - 块尾固定格式: `[restarts: u32 LE * num_restarts][num_restarts_and_flags: u32 LE]`.
- **可选块内 Hash Index**:
  - `num_restarts_and_flags` 编码规则: 当启用 Hash Index 时最高位 `1 << 31` (`HASH_INDEX_BIT`) 置位, 低 31 位为 `num_restarts`; 未启用时为纯 `num_restarts`.
  - 若开启 `enable_block_hash_index` 且 `num_restarts <= 253` (保留 `254 = EMPTY_BUCKET`, `255 = COLLISION_BUCKET`), 在 `restarts` 数组前追加 `[buckets: u8 * num_buckets][num_buckets: u8]` (按条目 `user_key` 哈希, 负载因子约 0.75).
  - **多版本安全约束**: Hash 桶记录的是该 `user_key` 首次出现对应的 restart index (`0..=252`). 若同一 `user_key` 存在多个版本跨越多 restart, 查找定位到桶记录的 restart 后仍向后顺序扫描直到遇到更大 `user_key` 或命中目标 `InternalKey`. 桶为 `COLLISION_BUCKET (255)` 时自动退化为在 `restarts` 上二分查找.

## 4. IndexBlock, FilterPolicy 与元数据块

- **IndexBlock**: 每条索引记录以当前 `DataBlock` 的 `last_key` 与下一 `DataBlock` 的 `first_key` 构造 `find_shortest_separator` 作为键, 值为 `BlockHandle` 编码. 最后一块使用 `find_short_successor`. 分隔键保留完整 `InternalKey` 结构 (`user_key` 缩短 + `MAX_SEQUENCE` (`(1 << 56) - 1`) 与 `ValueType::Put` 序列标签, 不丢失边界语义). IndexBlock 固定 `restart_interval = 1` 且由读取器显式标记, `find_index_handle_parts` 在单条目重启块上直接二分重启点并解码 `BlockHandle`, 不构造 `KeyScratch`/不重复比较; `decode_entry_header` 对三字段均 `< 0x80` 的单字节 varint 走内联快路径.
- **FilterPolicy 与 BlockedBloomFilterPolicy / BlockedBloom2FilterPolicy**:
  - `FilterPolicy` trait 定义 `name(&self) -> &str`, `create_filter(&self, user_keys: &[&[u8]]) -> Vec<u8>`, `key_may_match(&self, user_key: &[u8], filter: &[u8]) -> bool`, 并支持通过 `start_filter()` 提供流式构建器.
  - `BlockedBloomFilterPolicy` 与 `BlockedBloom2FilterPolicy`: 按 64B (512-bit) cache-line 分块, 默认 `bits_per_key = 10` (`num_probes = 6`), 并支持 `from_false_positive_rate(fpr)` 按 `-ln(fpr) / (ln(2)^2)` 精确换算每键位数. 通过 double-hashing 选定单个 64B block, 全部探测位均落在同一 cache-line 内. 尾字节记录 `num_probes` (`1..=30`), 块数由 `(filter.len() - 1) / 64` 推导.
- **MetaIndexBlock & 元数据块**:
  - Filter 块键名: `"filter.<policy_name>"`, 如 `"filter.aidb.BlockedBloom"`.
  - `RangeTombstone` 块键名: `"aidb.range_del"`, 顺序编码若干 `(start_user_key, end_user_key, sequence)` `RangeTombstone`.
  - Properties 块键名: `"aidb.properties"`, 编码 `SstProperties` (`cf_id`, `num_entries`, `num_deletions`, `num_merges`, `num_range_deletions`, `raw_key_size`, `raw_value_size`, `data_size`, `index_size`, `filter_size`, `creation_time`, `oldest_key_time`, `smallest_seqno`, `largest_seqno`, `filter_policy_name`, `compression_name`).
