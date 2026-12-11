# sstable: 构建与外部文件生成规约

定义在线落盘构建器 `SSTableBuilder` 与离线外部 SST 生成器 `SstFileWriter` 的写入约束, 元数据统计, 区间边界扩张及落盘持久性保证. 对应测试见 [builder-and-writer-test.md](./builder-and-writer-test.md).

## 1. SSTableBuilderOptions 与输出描述

- `SSTableBuilderOptions`:
  - `cf_id: u32`: 所属列族 ID.
  - `block_size: usize` (默认 4096): `DataBlock` 目标未压缩大小阈值.
  - `block_restart_interval: usize` (默认 16): Restart 间隔.
  - `enable_block_hash_index: bool` (默认 `true`): 是否为 `restarts <= 253` 的块生成块内 Hash Index.
  - `compression: CompressionType` (默认 `CompressionType::Lz4`): 数据块压缩算法.
  - `filter_policy: Option<Arc<dyn FilterPolicy>>` (默认 `Some(Arc::new(BlockedBloom2FilterPolicy::default()))`): 过滤器策略.
  - `prefix_extractor: Option<Arc<dyn SliceTransform>>` (默认 `None`): 可选 `PrefixExtractor`, 开启后同时写入 `prefix_filter.<name>` 元数据块.
  - `creation_time: u64`, `oldest_key_time: u64`: 秒级时间戳.
- `SstBuildOutput`:
  - `file_size: u64`: 落盘总字节数.
  - `num_entries: u64`: 数据条目数.
  - `smallest_key: Option<Bytes>`, `largest_key: Option<Bytes>`: 覆盖点键与 `RangeTombstone` 端点的全局最小/最大 `InternalKey`.
  - `smallest_seqno: SequenceNumber`, `largest_seqno: SequenceNumber`: 覆盖的最大/最小序列号.
  - `properties: SstProperties`: 完整元数据摘要.

## 2. SSTableBuilder 写入契约与约束

```mermaid
flowchart LR
  Init["Building: add / add_range_tombstone"] -->|校验键序递增| Buf["写入过滤缓冲与当前块"]
  Buf -->|"达到 block_size"| FlushBlk["压缩落盘 DataBlock 并写分隔键"]
  FlushBlk --> Init
  Init -->|"finish()"| Meta["写 Meta / Index / 48B Footer + sync_all"]
  Init -->|"abandon()"| Ab["Abandoned: 放弃构建"]
```

- **严格递增键序校验**: `add(&mut self, internal_key: &[u8], value: &[u8]) -> Result<()>` 必须校验 `internal_key` 长度合法 (`>= 8`), 且严格大于上一条已写入的 `internal_key` (`compare_internal_key(last, current) == Ordering::Less`). 违反顺序或重复键立即返回 `Error::InvalidArgument`.
- **状态机保护**: 仅 `Building` 状态允许 `add`, `add_range_tombstone`, `finish` 与 `abandon`; 已完成或已废弃后再次调用上述方法返回 `Error::InvalidState`.
- **块切分与刷写**: 每次 `add` 将去重 `user_key` 录入流式 `FilterBuilder` 或扁平无额外堆分配过滤缓冲并更新统计指标 (`num_entries`, `num_deletions`, `num_merges`, `raw_key_size`, `raw_value_size`, `smallest_seqno`, `largest_seqno`). 当当前块估算大小 `>= options.block_size` 时, 复用数据块与压缩输出缓冲并经 `256 KiB` 合并写缓冲刷写 `DataBlock`, 同时基于 `last_key` 与新键写入最短分隔键至 `IndexBlock`.
- **RangeTombstone 边界扩张**: `add_range_tombstone(&mut self, tombstone: RangeTombstone) -> Result<()>` 校验 `tombstone.start < tombstone.end`, 更新 `num_range_deletions`, 并使用 `(start, tombstone.sequence, ValueType::RangeDelete)` 与 `(end, MAX_SEQUENCE, ValueType::RangeDelete)` 扩张 `smallest_key` / `largest_key` 与 seqno 范围, 确保版本范围索引绝不遗漏区间墓碑.
- **`finish(mut self) -> Result<SstBuildOutput>`**:
  1. 刷写残留 `DataBlock` 并合并最终 `largest_key`;
  2. 写入 `Filter` 元数据块 (若配置 `filter_policy` 且至少有一个 key), `RangeTombstone` 元数据块 (若有墓碑), `SstProperties` 元数据块;
  3. 写入 `MetaIndexBlock` 与 `IndexBlock`, 写入 48B `Footer`, 刷空写缓冲;
  4. 调用 `writer.flush()`, 若 `use_fsync = true` 调用 `writer.sync_all()`, 否则调用 `writer.sync_data()`, 返回 `SstBuildOutput`.

## 3. SstFileWriter 外部 SST 生成

- `SstFileWriter` 封装 `SSTableBuilder`, 面向外部批量导入 (`ExternalSst`):
  - 提供 `put(&mut self, user_key: &[u8], value: &[u8]) -> Result<()>` 与 `delete(&mut self, user_key: &[u8]) -> Result<()>`, 复用内部键缓冲强制将 `SequenceNumber` 固定为 `0`, 并检查 `user_key` 严格递增.
  - `finish(self) -> Result<ExternalSstInfo>` 返回文件路径, `file_size`, `num_entries`, `smallest_user_key`, `largest_user_key` 及 `properties`.
  - 生成的文件可供 `SSTableReader` 通过 `global_seqno` 映射透明读取.
