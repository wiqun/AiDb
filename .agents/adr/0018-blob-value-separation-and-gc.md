---
status: Proposed
date: 2026-12-18
components: [sstable, manifest, compaction, db]
related: [0004-sstable-storage-format, 0005-manifest-batch-atomic-versioning, 0007-compaction-merge-and-write-stall, 0017-direct-superversion-readers-and-zero-copy-iter]
supersedes:
superseded_by:
reason:
---

# ADR-0018: 按列族可选的 Value-Block 分离与集成 Blob 文件回收

## 1. 问题与背景

`AiDb` 当前是纯 Leveled LSM-Tree, 所有 `ColumnFamily` 的 Value 内联存放于 `SSTable` 数据块. 每次 `Flush` 与 `Compaction` 都必须重复读写完整 Value, 对中等/大 Value 负载造成显著写放大与 SSD TBW 消耗. `AiKv` 现状正落在该问题区间:

1. `MetaCF` 支持最高 `32 KiB` 的 `InlineString` 与 `InlineJson`;
2. `SubkeyCF` 存放 `4 KiB` 稀疏分块, 集合元素值上限 `65_535 B`, 以及 JSON 与流条目;
3. 这些值在 `L0 -> L1 -> L2 -> Lmax` 压实中被反复搬运, 但真正的热工作集只占其中很小比例.

但该能力不是简单地在 `SSTable` 中放一个指针. `CompactionFilter` 当前按原始 `value: &[u8]` 判定 (`AiKv` 的 `MetaFilter` 直接从 Value 头部解码过期时间), `MergeOperator` 需要折叠逻辑值, 迭代器与点查需要返回逻辑值, `Manifest` 与 `Version` 必须跟踪不可变 Blob 文件的可达性与回收, `Checkpoint`, `ingest_external_file`, `delete_files_in_range_cf` 与槽迁移也必须感知 Blob 文件生命周期. 因此需要明确最小正确边界与分期范围.

## 2. 最终决策

1. **列族级可选配置**:
   - 在 `ColumnFamilyOptions` 增加 Blob 分离配置: `enable_blob_files`, `min_blob_size`, `blob_file_size`, `blob_compression`, Blob 回收比例与年龄阈值;
   - 默认关闭. 仅命中阈值且需外置的 Value 写入 Blob 文件, 小 Key/短 Value 继续内联以保证小值负载完全不受影响.
2. **格式与元数据边界**:
   - 在内部记录类型中引入明确的 Blob 引用类型 (`ValueType::BlobIndex` 或等价格式标记), 严禁通过在用户 Value 前加魔术前缀区分, 因为用户值任意字节合法且会破坏过滤器与合并算子;
   - `BlobIndex` 记录不可变 Blob 文件编号, 偏移, 长度, 压缩类型与校验信息; `SSTable` 属性统计内联条目与 Blob 引用条数/字节; 新格式不保留旧盘兼容;
   - `Manifest` 的 `VersionEdit` 增加 Blob 文件增删记录, `Version` 跟踪存活 Blob 文件及 `SSTable` 到 Blob 文件的引用关系; 只有当前 `Version` 与 `Snapshot` 均不再可达时才由延迟文件回收删除物理 Blob 文件.
3. **Compaction 语义与回收**:
   - 压实输出默认保留输入中的 `BlobIndex` 引用, 仅搬运 Key 与小引用, 不重复复制 Blob 载荷; 新写入或重写 Value 按阈值拆分到新 Blob 文件;
   - 当 Blob 文件的垃圾字节比例或年龄超过阈值时, 在压实过程中重写存活 Blob 到新 Blob 文件并原子切换 `VersionEdit`, 防止无限空间放大;
   - `CompactionFilter` 与 `MergeOperator` 契约保持逻辑值语义: 对启用了值检查过滤器的列族, 引擎须先解析逻辑值或在决策中明确限制; `AiKv` 第一阶段仅对 `SubkeyFilter` 不检查 Value 的 `SubkeyCF` 启用, `MetaCF` 在过滤器语义核实或元数据布局调整前保持内联.
4. **读路径与生命周期集成**:
   - 点查解密 `BlobIndex` 并经有界 Blob 缓存与批量读原语 (见 `ADR-0019`) 取回逻辑值, 缓存未命中时的额外 I/O 行为需在指标与文档中显式披露;
   - `DBIterator` 对 Blob 引用惰性解析并按需预读, 不改变逻辑有序遍历语义;
   - `Checkpoint` 必须包含可达 Blob 文件或显式物化; `SstFileWriter` 与 `ingest_external_file` 保持自包含内联 SST, 禁止导入悬空 Blob 引用; 槽迁移快照导出继续经 `StoreView` 输出自包含 SST;
   - `delete_files_in_range_cf` 卸载 `SSTable` 时同步释放对应 Blob 引用; `StorageMetrics` 增加 Blob 文件数/字节/引用与回收计数.
5. **跨仓推进顺序**:
   - `AiDb`: 先实现格式, 写路径, 读路径, 压实与元数据生命周期, 配套白盒及黑盒回归, 基准必须覆盖 `1 KiB` / `4 KiB` / `32 KiB` 覆写与 `TrivialMove` 干扰场景;
   - `AiKv`: 通过 `StorageConfig` 暴露按列族开关并完成配置校验与 `INFO` 指标; 先启用 `SubkeyCF`, 验证 `SlotMigration`, 快照与 `CompactionFilter` 行为后再评估 `MetaCF`;
   - 写放大降低 `3x~10x` 仅作为待验证目标, 不作为无条件收益承诺.

## 3. 否决的备选方案

- **备选方案 A: 在 Value 字节前缀写入 Blob 指针标记**:
  - **放弃原因**: 用户值任意二进制合法, 存在语义歧义与伪造风险, 会破坏 `CompactionFilter`, `MergeOperator`, `DUMP`/`RESTORE` 与损坏检测.
- **备选方案 B: 仅在 `AiKv` 编码层拆分大值为更多 `Subkey` 行**:
  - **放弃原因**: 仍需在 `SubkeyCF` 压实中搬运全部载荷, 无法解决底层 LSM 写放大, 且把存储引擎问题转嫁给业务编码.
- **备选方案 C: 只通过 `FileSystem` 包装器把大值写到外部文件**:
  - **放弃原因**: 引擎不知道哪些是 Value, 无法保证快照一致性, 引用可达性, 压实回收与原子 Manifest 切换, 泄漏与悬挂引用风险不可控.
- **备选方案 D: 每个 SST 绑定固定伴随 Blob 并在每次压实重写全部值**:
  - **放弃原因**: 简单但失去压实期保留 Blob 引用的核心收益, 写放大改善有限; 仅可作为退化配置, 不作为主方案.
- **备选方案 E: 首日对所有列族全局开启且不修改过滤器契约**:
  - **放弃原因**: `MetaFilter` 需要读取 Value 头部, 直接外置会使过滤器失效或触发额外大值读; 属于语义与性能双重风险.

## 4. 影响与妥协代价

- **正面收益**: 对中等/大值覆写负载显著降低 Compaction 读写字节与 TBW 消耗, 降低 `WriteStall` 与压实尾延迟, 并为冷层卸载与 Blob 缓存提供独立粒度.
- **妥协与限制**: 需要新增格式, Manifest 记录, 引用计数/可达性, Blob 缓存, 迭代器解析与回收状态机; 点查未命中需要额外 I/O; 小 Blob 或压缩率高的值可能产生负收益; 无旧格式兼容负担; 在真正量化前必须通过基准证伪和参数校准.
