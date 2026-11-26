---
status: Accepted
date: 2026-11-26
components: [common, cache, wal, memtable, manifest, sstable, compaction, db]
related: []
supersedes:
superseded_by:
reason:
---

# ADR-0001: 8 组件单向无环 DAG, 公开 API 边界与全仓 Safe Rust

## 1. 问题与背景

重构后的 `AiDb` 定位为纯同步, 零运行时耦合的嵌入式 LSM-Tree 存储引擎. 历史对照组 `aidb-origin` 存在以下结构性问题:
1. 存储引擎与集群控制面, 远端备份管理及 OpenTelemetry SDK 强耦合, 引入重型异步依赖并膨胀编译与维护成本;
2. `engine/db` 内部模块边界不清, 且出现全局静态可变映射 (`DIR_IDS`, `BLOOM_FALSE_POSITIVES`) 与裸指针 `unsafe` 并发原语;
3. 缺少可注入的同步文件系统抽象, 导致断电 torn write 与 `ENOSPC` 等故障测试难以在本地与 CI 确定性复现.

需要在从零重构之初锁定清晰的组件分层依赖, 公开 API 能力边界与内存安全红线.

## 2. 最终决策

1. **8 组件单向无环 DAG**:
   - 基础层 `common`: 承载类型化 `Error`/`Result`, 配置体系 (`Options`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions`), 键/帧基元 (`InternalKey`, `SequenceNumber`, `ValueType`, `RangeTombstone`, 32 KiB `LogRecord` 帧编解码器), 同步 `FileSystem` Trait (`PosixFs` / 测试用 `FaultFs`), 无锁原子 `Statistics` 快照结构及扩展回调 Trait (`MergeOperator`, `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`).
   - 原子层 `cache`, `wal`, `memtable`, `manifest` (仅依赖 `common`) 与 `sstable` (依赖 `common`, `cache`). 将 `manifest` 与 `sstable` 解耦, 避免元数据与块级存储双向依赖.
   - 协同层 `compaction`: 依赖 `common`, `sstable`, `manifest`.
   - 编排层 `db`: 依赖上述全部组件, 对外暴露最终产品 API.
2. **公开 API「留, 增, 砍」定界**:
   - **保留并精炼**: `get`, `get_pinned` (`PinnableSlice`/`Bytes`), `multi_get`, `key_exists`, `put`, `delete`, `delete_range`, `write(WriteBatch)`, `Snapshot`, 双向 `DBIterator`, `flush`, `compact_range`, `Checkpoint` 硬链接目录快照, `CompactionFilter` (含 `CompactionPointReader`) 与 `CompactionRemovalListener`.
   - **新增**: 原生 `MergeOperator` (`merge` 写入原语与读/压实期折叠), `SstFileWriter` 与 `ingest_external_file` (外部 SST 零重写导入).
   - **裁剪移出内核**: 彻底移除 `cluster/`, `backup/` (内核仅提供 `Checkpoint` 目录快照, 远端增量备份由上层工具承担) 与内置 OTel/Prometheus 导出器 (内核仅暴露零外部依赖的原子 `Statistics` 快照).
3. **全仓 Safe Rust 与零全局单例**:
   - 全仓启用 `#![forbid(unsafe_code)]`, 严禁任何裸指针并发技巧或 `unsafe` 块;
   - 严禁全局可变静态单例, 所有缓存, 线程池, 统计与 `FileSystem` 均按 `DB` 实例或显式 `Arc` 注入管理.

## 3. 否决的备选方案

- **备选方案 A: 单一大 `engine` 模块或允许同层组件互相调用**:
  - **放弃原因**: 极易退化为隐式循环依赖与大锁耦合, 破坏自底向上独立装配与契约级白盒测试边界.
- **备选方案 B: 在 `AiDb` 内保留 `backup` 与 OpenTelemetry Exporter**:
  - **放弃原因**: `backup` 引入加密/校验/存储后端依赖且上层 `AiKv` 零调用; OTel SDK 绑定重型异步与导出依赖, 与轻量嵌入式纯同步内核定位冲突.
- **备选方案 C: 首版在热路径保留局部 `unsafe` 并直接裸调 `std::fs`**:
  - **放弃原因**: `unsafe` 裸指针在复杂并发状态机下维护成本与 UAF 风险极高; 直接裸调 `std::fs` 使断电/磁盘满故障注入无法做到确定性单元测试覆盖.

## 4. 影响与妥协代价

- **获得收益**: 依赖拓扑严格单向无环, 支持第 2~5 步组件并行开发与独立验证; `FileSystem` Trait 使损坏与故障测试无需内核故障注入即可在 CI 稳定运行; `#![forbid(unsafe_code)]` 从编译器层面消除内存安全隐患.
- **妥协与限制**: `FileSystem` 虚表/泛型分发会带来极微小的间接调用开销 (相对于磁盘 I/O 与锁竞争可忽略); 若未来基准测试证实某具体热路径存在不可消除的安全抽象瓶颈, 必须通过新增独立 ADR 局部放开并接入 Miri 验证.
