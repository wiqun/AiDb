---
status: Accepted
date: 2026-11-26
components: [common, cache, sstable]
related: [0001-layered-dag-and-public-api]
supersedes:
superseded_by:
reason:
---

# ADR-0004: SSTable 物理格式, 统一先验 CRC32C 与压缩 Filter 策略

## 1. 问题与背景

`SSTable` 作为引擎的核心不可变落盘单元, 若格式设计不够严谨, 在多列族, 坏盘检测与离线灌数场景下会暴露四类缺陷:
1. Meta Block 裸写无统一块级校验, 且 `DataBlock` 解码时若先执行解压再计算校验和, 损坏字节可能触发解压器异常; 若保留环境变量跳过校验的后门则会破坏完整性边界;
2. 压缩算法受限于单一全局配置且依赖编译 feature 门控隐式切换默认值, 无法按列族或层级差异化配置;
3. `SstProperties` 缺少 `column_family_id`, 删除/范围删除与 `MergeOperand` 计数, 无法支撑多 CF 隔离校验与基于墓碑密度的 Compaction 评分;
4. 缺少面向外部批量灌数的 `SstFileWriter` 与零重写序列号映射支持.

## 2. 最终决策

定义统一的 `SSTable` 落盘格式, 通过 8B `MagicNumber` `b"AIDBSST1"` 标识格式代次:

1. **整体文件布局**:
   - 顺序布局: `[Data Blocks...][Meta Blocks: Filter / RangeTombstone / Properties][MetaIndex Block][Index Block][Footer (48B)]`;
   - `Footer` 固定 `48B`: 包含 `MetaIndexHandle` 与 `IndexHandle` (前 `36B` 连续 `varint` 编码与零填充), 覆盖前 `36B` 的 `4B` `CRC32C` 与 `8B` `MagicNumber` (`b"AIDBSST1"`).
2. **全块统一 5B Trailer 与先验校验**:
   - Data, Index, Filter, RangeTombstone, Properties, MetaIndex **全部 Block** 均携带统一 5B Trailer: `[compression_type: 1B][crc32c: 4B LE]`;
   - `CRC32C` 统一覆盖**压缩后的落盘字节 + `compression_type`**, 读盘时必须**先验 CRC32C 再执行解压**, 严禁将未校验字节送入解压器, 且严禁任何跳过校验的环境变量开关.
3. **块内编码与索引**:
   - `DataBlock` 采用 Varint32 前缀压缩 + Restart Points + 尾部可选紧凑 Hash Index (加速高频点查);
   - `IndexBlock` 使用 Shortest Separator 最短分隔键减小索引体积与二分比较开销.
4. **压缩策略**:
   - 默认内置零 C 依赖纯 Rust 压缩算法: `None`, `Lz4` (`lz4_flex`), `Snappy` (`snap`), 并支持通过 Cargo feature 可选启用 `Zstd`;
   - 支持按层级配置压缩 (`compression_per_level`), 使上层热数据 (`L0`/`L1`) 可选低延迟 `None`/`Lz4`, 底层冷数据可选高压缩比 `Lz4`/`Zstd`.
5. **Filter, 增强属性与外部导入**:
   - 默认使用 `64B` (512-bit) Cache-line Blocked Bloom Filter (通过 `FilterPolicy` Trait 抽象预留 Ribbon Filter 扩展);
   - `RangeTombstone` 存独立 Meta Block, 打开 `SSTableReader` 时加载构建 `FragmentedRangeTombstones`;
   - `SstProperties` 新增 `column_family_id`, `num_deletions`, `num_range_deletions`, `num_merge_operands`, `creation_time_secs`;
   - 公开 `SstFileWriter` 生成 `seq = 0` 的外部 SST 文件, 配合 `FileMetaData.global_seqno` 在读取时零重写映射为分配的全局序列号.

## 3. 否决的备选方案

- **备选方案 A: 仅对 Data/Index Block 校验或先解压后校验**:
  - **放弃原因**: Meta Block 损坏无法被及时发现, 先解压后校验在压缩载荷损坏时存在内存放大与解压失败误判风险.
- **备选方案 B: 强制默认启用 C 语言压缩库或单一全局压缩配置**:
  - **放弃原因**: C 依赖增加跨平台构建复杂度; 单一压缩选项无法同时满足上层低延迟与底层高压缩率诉求.
- **备选方案 C: `ingest_external_file` 时重写整个外部 SST 以填入全局 `SequenceNumber`**:
  - **放弃原因**: 大文件全量重写 I/O 放大严重, 抵消了外部导入的吞吐优势.

## 4. 影响与妥协代价

- **获得收益**: 任意块级介质损坏均在解压前被 `CRC32C` 精确拦截; 纯 Rust 默认压缩开箱即用; 增强属性直接赋能墓碑感知压实与零重写外部导入.
- **妥协与限制**: 每个 Meta Block 额外增加 5B Trailer 与一次 `CRC32C` 计算开销; 按落盘字节计算 CRC 意味着重新压缩会改变校验值, 但大幅提升了读路径抗损坏鲁棒性.
