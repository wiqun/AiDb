# sstable 组件

原子静态表文件组件, 负责不可变分层文件的物理布局, 统一块级校验, 按层压缩, Filter 构建以及外部 SST 生成与读取.

## 1. 职责边界

- **做什么**:
  - 实现 `SSTable` 文件布局: 前缀压缩 + Restart Points + 可选块内 Hash Index 的 `DataBlock`, 最短分隔键 `IndexBlock`, `MetaBlock` (64B Cache-line Blocked Bloom / `FilterPolicy`, `RangeDel`, 增强 `SstProperties`), `MetaIndexBlock` 与带 CRC32C 的 48B `Footer`;
  - 强制所有块携带统一 5B Trailer (`compression_type: 1B` + `crc32c: 4B LE`), 基于压缩后载荷计算校验码并先验校验再解压;
  - 支持零 C 依赖纯 Rust `None`/`Lz4`/`Snappy` 与可选 `Zstd` 按层压缩策略;
  - 提供 `SSTableBuilder`, `SstFileWriter` (生成 `seq = 0` 外部 SST), `SSTableReader` (支持 `global_seqno` 映射与 `ReadOptions::fill_cache`) 与双向 `SSTableIterator`.
- **不做什么**:
  - 不决定层间文件归属与压实调度, 不直接修改 `MANIFEST`, 不忽略任何块级校验错误.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md), [cache](../cache/README.md).

## 3. 核心对外抽象

- 读写构建: `SSTableBuilder`, `SstFileWriter`, `SSTableReader`, `SSTableIterator`
- 元数据与过滤: `Footer`, `BlockHandle`, `SstProperties`, `FilterPolicy`, `BlockedBloomFilter`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0004](../../.agents/adr/0004-sstable-storage-format.md), [ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md).
- 组件契约状态: 契约文档 `src/sstable/specs/` 与白盒测试待组件契约阶段补齐.
