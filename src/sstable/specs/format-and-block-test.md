# 格式与块级存储白盒测试计划

针对 [format-and-block.md](./format-and-block.md) 的物理布局, CRC32C 校验, 压缩算法, 块内 Hash Index 与布隆过滤器建立白盒验证.

## 1. Footer 与 BlockHandle 编解码测试

- `footer_roundtrip_and_corruption`: 验证有效 `metaindex_handle` 与 `index_handle` 编码固定 48 字节, 解码后完全一致; 篡改任意载荷字节, 篡改校验码或修改 Magic 字节均返回 `Error::Corruption`; 截断长度 `< 48` 返回 `Error::Corruption`.

## 2. 5B Trailer 与按层压缩测试

- `block_trailer_checksum_before_decompress`: 分别使用 `CompressionType::None`, `Lz4`, `Snappy` 写入数据块并读取还原; 构造损坏压缩载荷的字节流 (修改 payload 中间字节但保留错误/正确长度头), 验证在 `verify_checksums = true` 时在解压前即被 CRC32C 拦截并返回 `Error::Corruption`, 不会触发解压器 panic 或解码错误; 验证 `verify_checksums = false` 时跳过 CRC 检查.
- `compression_fallback_to_none`: 对高熵随机字节启用 `Lz4`/`Snappy` 时, 若压缩后未缩小体积, 验证块 Trailer 自动记录 `CompressionType::None`.
- `zstd_feature_gate`: 验证在未启用 `zstd` feature 时调用 `CompressionType::Zstd.validate_supported()` 返回 `Error::InvalidArgument`; 在 `--all-features` 下完成 roundtrip.

## 3. DataBlock 前缀压缩与 Hash Index 测试

- `data_block_prefix_compression_and_seek`: 构造多组共享前缀的 `InternalKey`, 以 `restart_interval = 4` 与 `16` 构建 `DataBlock`, 验证 `BlockIterator` 的 `seek_to_first`, `seek_to_last`, `seek(target)`, `next`, `prev` 全量遍历与原数据集严格一致.
- `data_block_hash_index_multi_version_and_collision`:
  - 构造同一 `user_key` 带有多个降序 `SequenceNumber` 跨越多 restart 的样本, 开启 `enable_block_hash_index = true`, 验证 `seek` 能精准命中最新版本及指定历史版本;
  - 构造超过 253 个 restarts 的大块, 验证自动禁用 Hash Index 而不越界或 panic;
  - 构造哈希碰撞桶 (`COLLISION_BUCKET`), 验证自动回退到 restarts 二分查找且结果正确.

## 4. IndexBlock, Bloom Filter 与元数据测试

- `shortest_separator_preserves_order`: 对多组相邻 `InternalKey` (`last_key < next_first_key`) 生成 `find_shortest_separator`, 验证满足 `last_key <= sep < next_first_key`.
- `blocked_bloom_filter_zero_false_negative_and_fpr`: 插入 10,000 个随机 key, 验证所有已插入 key 的 `key_may_match` 100% 返回 `true` (零假阴性), 未插入 key 的假阳性率 `< 2%`.
- `properties_and_range_del_roundtrip`: 编码并解码包含多条 `RangeTombstone` 与完整指标字段的 `SstProperties`, 验证所有字段无损还原.
