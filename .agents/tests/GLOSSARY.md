# 黑盒验收与基准术语

本文件定义 `AiDb` 外部黑盒测试与性能基准套件专属术语, 仅作仓根 [GLOSSARY.md](../../GLOSSARY.md) 的单向增量补充, 严禁重定义或覆盖仓根已有术语.

## 核心概念

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 | 禁用同义词 |
| :--- | :--- | :--- | :--- |
| `UserStorageContract` | 用户存储契约 | 完全独立于任何存储引擎内部实现与具体 Rust Crate 的外部行为规范, 定义嵌入式 LSM 引擎应兑现的读写, 一致性, 故障恢复与观测语义 | `EngineSpec`, `ApiContract` |
| `CoreContract` | 核心契约 | 用户存储契约的 Layer A 通用子集, 覆盖多列族, 原子写批, 快照, 双向迭代, 区间删除, 标准合并算子, 基础压实过滤, 目录快照, 外部导入, 崩溃恢复与损坏拦截, 要求 `AiDb` 与 `RocksDB` 100% 同码等价通过 | `BaseContract`, `CommonSuite` |
| `ExtensionContract` | 扩展契约 | 用户存储契约的 Layer B 宿主专有子集, 承载上层业务所需的 `CompactionFilter::filter_with_reader`, `CompactionRemovalListener` 与 `MergeOutput::Delete` 等扩展能力 | `HostExt`, `CustomContract` |
| `GoldenOracle` | 黄金标尺 | 在核心契约验证中作为独立对照基准的外部成熟实现 (`RocksDB`) 及并发随机压测中维护预期状态的内存参考模型 (`BTreeMap`) | `RefModel`, `BaselineOracle` |
| `DiskLayout` | 磁盘物理布局 | 测试按公开目录约定发现的 `WAL` 日志与 `SSTable` 数据文件集合, 仅用于黑盒损坏注入与尾部半写模拟, 严禁解析内部私有结构 | `OnDiskFormat`, `RawFiles` |
| `DualPhaseTombstoneBench` | 双阶段墓碑基准 | 针对高墓碑密度场景的两段式评测口径: 先测大量删除后的自然稳态扫描性能, 再测显式 `compact_range` 后的纯扫描性能 | `TombstoneBench`, `TwoStepScan` |
| `WriteAmplification` | 写放大 | `(WAL + Flush + Compaction 写入总字节) / 逻辑写入字节`, 衡量 LSM-Tree 持久化写入额外开销 | `WriteAmp`, `WaRatio` |
| `SpaceAmplification` | 空间放大 | `数据目录物理总字节 / 逻辑有效数据集字节`, 衡量磁盘空间利用效率 | `SpaceAmp`, `SaRatio` |
