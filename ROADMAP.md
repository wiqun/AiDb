# 重构装配顺序

当从零构建或重构 `AiDb` 时, 保持 `.agents/adr/` 与 `.agents/tests/` 不变, 沿以下无环依赖拓扑 (DAG) 自底向上逐层生成与层级递进验证, 严禁跳步或遗留未实现的半成品.

## 1. 组件装配拓扑与分步门禁

```mermaid
flowchart TD
    S1["1. common"] --> S3["3. wal"]
    S1 --> S4["4. memtable"]
    S1 --> S5["5. manifest"]
    S1 --> S2["2. cache"]
    S2 --> S6["6. sstable"]
    S5 --> S7["7. compaction"]
    S6 --> S7
    S3 --> S8["8. db"]
    S4 --> S8
    S7 --> S8
    S8 --> S9["9. 黑盒总验收"]

    classDef base fill:#f1f3f5,stroke:#868e96,color:#343a40
    classDef atomic fill:#d0ebff,stroke:#1c7ed6,color:#0b3d70
    classDef coord fill:#ffe8cc,stroke:#f76707,color:#7c2d00
    classDef orch fill:#e5dbff,stroke:#7950f2,color:#3b1f82
    classDef verify fill:#d3f9d8,stroke:#2b8a3e,color:#1b4332

    class S1 base
    class S2,S3,S4,S5,S6 atomic
    class S7 coord
    class S8 orch
    class S9 verify
```

> 图例: 灰 = 基础组件 | 蓝 = 原子组件 | 橙 = 协同组件 | 紫 = 编排组件 | 绿 = 黑盒验收

1. **Step 1:** `common`
   - **加载文档**: [src/common/README.md](./src/common/README.md) 及 `src/common/specs/`
   - **验收门禁**: `cargo test common::` 与 `cargo clippy --all-targets --all-features -- -D warnings` 100% 通过 (含 `FaultFs` 故障模拟基元测试).
2. **Step 2:** `cache` (与 Step 3~5 可并行)
   - **加载文档**: [src/cache/README.md](./src/cache/README.md), `src/cache/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test cache::` 100% 通过 (重点验证 High-Pri Pool Pin 保护与 Midpoint LRU 抗扫描污染).
3. **Step 3:** `wal` (与 Step 2, 4, 5 可并行)
   - **加载文档**: [src/wal/README.md](./src/wal/README.md), `src/wal/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test wal::` 100% 通过 (重点验证 32 KiB 跨块分片, 尾部截断自愈与中间坏块 `Corruption`).
4. **Step 4:** `memtable` (与 Step 2, 3, 5 可并行)
   - **加载文档**: [src/memtable/README.md](./src/memtable/README.md), `src/memtable/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test memtable::` 100% 通过 (重点验证并发跳表读写与 `RangeTombstone` 覆盖).
5. **Step 5:** `manifest` (与 Step 2~4 可并行)
   - **加载文档**: [src/manifest/README.md](./src/manifest/README.md), `src/manifest/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test manifest::` 100% 通过 (重点验证批量 `VersionEdit`, 轮转与 `CURRENT` 原子切换).
6. **Step 6:** `sstable`
   - **加载文档**: [src/sstable/README.md](./src/sstable/README.md), `src/sstable/specs/` 及依赖组件 [common](./src/common/README.md), [cache](./src/cache/README.md) 的 `README.md`
   - **验收门禁**: `cargo test sstable::` 100% 通过 (重点验证全块先验 CRC32C, 按层压缩, Bloom Filter 与 `SstFileWriter`).
7. **Step 7:** `compaction`
   - **加载文档**: [src/compaction/README.md](./src/compaction/README.md), `src/compaction/specs/` 及依赖组件 [common](./src/common/README.md), [sstable](./src/sstable/README.md), [manifest](./src/manifest/README.md) 的 `README.md`
   - **验收门禁**: `cargo test compaction::` 100% 通过 (重点验证墓碑密度评分, `Snapshot` 边界 `MergeOperator` 与 `CompactionFilter`).
8. **Step 8:** `db`
   - **加载文档**: [src/db/README.md](./src/db/README.md), `src/db/specs/` 及全部依赖组件 `README.md`
   - **验收门禁**: `cargo test db::` 组件白盒测试 100% 通过 (含多 `ColumnFamily` 原子 `WriteBatch`, `SuperVersion` 并发压测, `FaultFs` 崩溃恢复与 `BackgroundError` 降级).
9. **Step 9: 外部黑盒递进总验收**
   - **加载文档**: [.agents/tests/README.md](./.agents/tests/README.md)
   - **验收门禁**: 完成前置环境检查与数据预热后, 按顺序递进通过 **常规功能 (**`functional/`**)** -> **容错稳定性 (**`resilience/`**)** -> **性能基准 (**`benchmark/`**)**.

## 2. 重构更优判定标准

重构全部装配完成后, 必须对照历史对照组 `aidb-origin` (`reference/aidb-origin/src/` 非集群内核基线) 完成以下多维度综合评估:

| 评估维度             | 验收标准与对比项                                                                                                                                  | 重构前基线                                                                                                  | 重构后结果                                                                                                                                                                                                                                                                                                                                                        |
| :--------------- | :---------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. 重构目的达成度**   | 是否彻底消除历史架构短板并兑现全部核心 ADR                                                                                                                   | 单键空间, 5 把 `RwLock` 拆锁, 单池 LRU + `RowCache`, 单操作 WAL + 全量内存恢复, 无 `MergeOperator`, 逐条 `Manifest` `fsync` | 多 `ColumnFamily` 隔离, `SuperVersion` 无锁读, 分级防污染 `BlockCache`, 批级 WAL + 流式有界恢复, 全块先验 CRC32C, 原生 `MergeOperator`, 批量 `Manifest`, 平滑 `WriteStall`                                                                                                                                                                                                                |
| **2. 功能与可靠性等价性** | `.agents/tests/functional/` 常规功能与 `.agents/tests/resilience/` 容错黑盒通过率 (含 `FaultFs` torn write, `ENOSPC`, 中间坏块拦截与 `kill -9` 重启); 恢复期内存峰值有界 | `RowCache` 复杂失效边界; 恢复期全量物化 `Vec<WalEntry>`; 环境变量跳过校验后门                                                 | 100% 通过; 恢复期内存严格受 `write_buffer_size` 约束; 零校验跳过后门                                                                                                                                                                                                                                                                                                            |
| **3. 服务性能表现**    | 同硬件运行 `.agents/tests/benchmark/` 对照 `RocksDB` 黄金标尺 (`--release`, 通用 + 业务专项)                                                               | 初始基线 (`R1`): 读路径/并发写落后 `RocksDB`                                                                       | Round 06 双平台终验里程碑: Linux (`WiqunWsl`) `--profile full --suite all` 同口径 `fdatasync` **17/18 项领先 + 1 项基本持平 (`write_batch_sync 90.7%`), 0 项吞吐落后** (`write_seq 447.5K`, `write_rand 361.9K`, `write_batch_nosync 142.3K`, `read_hot_1pct 3.04M`, `read_cold 951.3K`, `read_miss_bloom 9.88M`, `read_while_writing 1.24M` (`P99` 低 `2.46x`), `scan_hotget 2.04M`, `tombstone_natural 927` (`7.24x`), `hot_counter_merge 741.4K`, `bulk_ingest_sst 993.1 MB/s`); macOS (`Mac`) 基线 `12/17` 领先 + `4` 持平 |
| **4. 架构与代码精简度**  | 组件 DAG 清晰度, 内存安全红线 (`#![forbid(unsafe_code)]`, 零全局可变单例, 非测试代码零 `unwrap`/`expect`/`panic`), 单文件 `<= 800` 行与核心源码总量                          | 含裸指针 `unsafe` 与全局可变静态映射; 非集群内核源码 `20,887` 行                                                            | 8 组件严格无环 DAG; 全仓零 `unsafe` 与零全局可变单例; 核心非测试源码 `15,391` 行 (达成 `<= 16,000` 行目标, 另含 `5,303` 行白盒测试)                                                                                                                                                                                                                                                             |
