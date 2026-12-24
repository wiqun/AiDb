# sstable 组件

原子静态表文件组件, 负责不可变分层文件的物理布局, 统一块级校验, 按层压缩, Filter 构建以及外部 SST 生成与读取.

## 1. 职责边界

- **做什么**:
  - 实现 `SSTable` 文件布局: 前缀压缩 + Restart Points + 可选块内 Hash Index 的 `DataBlock`, 最短分隔键 `IndexBlock`, `MetaBlock` (64B Cache-line Blocked Bloom / `FilterPolicy`, `RangeTombstone`, `SstProperties`), `MetaIndexBlock` 与带 CRC32C 的 48B `Footer`;
  - 强制所有块携带统一 5B Trailer (`compression_type: 1B` + `masked_crc32c: 4B LE`), 基于压缩后载荷计算校验码并先验校验再解压;
  - 支持零 C 依赖纯 Rust `None`/`Lz4`/`Snappy` 与可选 `Zstd` 按层压缩策略;
  - 提供 `SSTableBuilder`, `SstFileWriter` (生成 `seq = 0` 外部 SST), `SSTableReader` (支持 `global_seqno` 映射与 `ReadOptions::fill_cache`), `SstReaderCache` (16 分片无锁读热路径缓存) 与双向 `SSTableIterator`.
- **不做什么**:
  - 不决定层间文件归属与压实调度, 不直接修改 `MANIFEST`, 不忽略任何块级校验错误.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md), [cache](../cache/README.md).

## 3. 核心对外抽象

- 格式与元数据: `BlockHandle`, `Footer`, `FilterPolicy`, `BlockedBloomFilterPolicy`, `BlockedBloom2FilterPolicy`, `SstProperties`
- 构建与外部生成: `SSTableBuilderOptions`, `SstBuildOutput`, `SSTableBuilder`, `ExternalSstInfo`, `SstFileWriter`
- 读取与迭代: `SSTableOpenOptions`, `SstLookup`, `SSTableReader`, `SstTableOpener`, `SstReaderCache`, `SSTableIterator`

## 4. 关联决策与详细契约导航

- 关联决策: [存储格式 ADR-0004](../../.agents/adr/0004-sstable-storage-format.md), [Reader 缓存 ADR-0008](../../.agents/adr/0008-sst-reader-cache-and-deferred-file-gc.md), [前缀 Bloom ADR-0010](../../.agents/adr/0010-prefix-bloom-parsed-cache-and-lockfree-read.md), [流式 Bloom 与零拷贝 ADR-0017](../../.agents/adr/0017-direct-superversion-readers-and-zero-copy-iter.md), [批量读原语 ADR-0019](../../.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md).
- 格式与块级存储规约: [specs/format-and-block.md](./specs/format-and-block.md) | 对应组件白盒: [specs/format-and-block-test.md](./specs/format-and-block-test.md)
- 构建与外部生成规约: [specs/builder-and-writer.md](./specs/builder-and-writer.md) | 对应组件白盒: [specs/builder-and-writer-test.md](./specs/builder-and-writer-test.md)
- 读取与双向迭代规约: [specs/reader-and-iterator.md](./specs/reader-and-iterator.md) | 对应组件白盒: [specs/reader-and-iterator-test.md](./specs/reader-and-iterator-test.md)
