# 重构装配顺序

当从零构建或重构 `AiDb` 时, 保持 `.agents/adr/` 与 `.agents/tests/` 不变, 沿以下无环依赖拓扑 (DAG) 自底向上逐层生成与层级递进验证, 严禁跳步或遗留未实现的半成品.

## 1. 组件装配拓扑与分步门禁

```mermaid
flowchart TD
    S1["Step 1: common 基础层"] --> S2["Step 2: cache 原子层"]
    S1 --> S3["Step 3: wal 原子层"]
    S1 --> S4["Step 4: memtable 原子层"]
    S1 --> S5["Step 5: manifest 原子层"]
    S2 --> S6["Step 6: sstable 原子层"]
    S1 --> S6
    S6 --> S7["Step 7: compaction 协同层"]
    S5 --> S7
    S1 --> S7
    S3 --> S8["Step 8: db 编排层"]
    S4 --> S8
    S7 --> S8
    S8 --> S9["Step 9: 外部黑盒递进总验收"]
```

1. **Step 1: `common`**
   - **加载文档**: [src/common/README.md](./src/common/README.md) 及 `src/common/specs/`
   - **验收门禁**: `cargo test common::` 与 `cargo clippy --all-targets --all-features -- -D warnings` 100% 通过 (含 `FaultFs` 故障模拟基元测试).
2. **Step 2: `cache`** (与 Step 3~5 可并行)
   - **加载文档**: [src/cache/README.md](./src/cache/README.md), `src/cache/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test cache::` 100% 通过 (重点验证 High-Pri Pool Pin 保护与 Midpoint LRU 抗扫描污染).
3. **Step 3: `wal`** (与 Step 2, 4, 5 可并行)
   - **加载文档**: [src/wal/README.md](./src/wal/README.md), `src/wal/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test wal::` 100% 通过 (重点验证 32 KiB 跨块分片, 尾部截断自愈与中间坏块 `Corruption`).
4. **Step 4: `memtable`** (与 Step 2, 3, 5 可并行)
   - **加载文档**: [src/memtable/README.md](./src/memtable/README.md), `src/memtable/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test memtable::` 100% 通过 (重点验证并发跳表读写与 `RangeTombstone` 覆盖).
5. **Step 5: `manifest`** (与 Step 2~4 可并行)
   - **加载文档**: [src/manifest/README.md](./src/manifest/README.md), `src/manifest/specs/` 及 [src/common/README.md](./src/common/README.md)
   - **验收门禁**: `cargo test manifest::` 100% 通过 (重点验证批量 `VersionEdit`, 轮转与 `CURRENT` 原子切换).
6. **Step 6: `sstable`**
   - **加载文档**: [src/sstable/README.md](./src/sstable/README.md), `src/sstable/specs/` 及上游 [common](./src/common/README.md), [cache](./src/cache/README.md) 的 `README.md`
   - **验收门禁**: `cargo test sstable::` 100% 通过 (重点验证全块先验 CRC32C, 按层压缩, Bloom Filter 与 `SstFileWriter`).
7. **Step 7: `compaction`**
   - **加载文档**: [src/compaction/README.md](./src/compaction/README.md), `src/compaction/specs/` 及上游 [common](./src/common/README.md), [sstable](./src/sstable/README.md), [manifest](./src/manifest/README.md) 的 `README.md`
   - **验收门禁**: `cargo test compaction::` 100% 通过 (重点验证墓碑密度评分, `Snapshot` 边界 `MergeOperator` 与 `CompactionFilter`).
8. **Step 8: `db`**
   - **加载文档**: [src/db/README.md](./src/db/README.md), `src/db/specs/` 及全部下游组件 `README.md`
   - **验收门禁**: `cargo test db::` 与 `tests/` 跨组件白盒集成测试 100% 通过 (含多 CF 原子批, `SuperVersion` 并发压测, `FaultFs` 崩溃恢复与 `BackgroundError` 降级).
9. **Step 9: 外部黑盒递进总验收**
   - **加载文档**: [.agents/tests/README.md](./.agents/tests/README.md)
   - **验收门禁**: 完成前置环境检查与数据预热后, 按顺序递进通过 **常规功能测试** -> **破坏性功能测试** -> **性能基准测试对比**.

## 2. 重构更优判定标准

重构全部装配完成后, 必须对照历史对照组 `aidb-origin` (`reference/aidb-origin/src/` 非集群内核基线) 完成以下多维度综合评估:

| 评估维度 | 验收标准与对比项 | 重构前基线 (`aidb-origin`) | 重构后目标 |
| :--- | :--- | :--- | :--- |
| **1. 重构目的达成度** | 是否彻底消除历史架构短板并兑现全部核心 ADR | 单键空间, 5 把 `RwLock` 拆锁, 单池 LRU + `RowCache`, 单 op WAL + 全量内存恢复, 无 `MergeOperator`, 逐条 `Manifest` `fsync` | 多 `ColumnFamily` 隔离, `SuperVersion` 无锁读, 分级防污染 `BlockCache`, 批级 WAL + 流式有界恢复, 全块先验 CRC32C, 原生 `MergeOperator`, 批量 `Manifest`, 平滑 `WriteStall` |
| **2. 功能与可靠性等价性** | `.agents/tests/functional/` 常规功能与破坏性黑盒测试通过率 (含 `FaultFs` torn write, `ENOSPC`, 中间坏块拦截与 `kill -9` 重启); 恢复期内存峰值有界 | `RowCache` 复杂失效边界; 恢复期全量物化 `Vec<WalEntry>`; 环境变量跳过校验后门 | 100% 通过; 恢复期内存严格受 `write_buffer_size` 约束; 零校验跳过后门 |
| **3. 服务性能表现** | 同硬件运行 `.agents/tests/benchmark/` 对照基线: 混合扫描 + 点查热块命中率, 高并发 `WriteBatch` 吞吐, 写盘/Manifest 刷盘期间 P999 尾延迟毛刺 | 待同机 `.agents/tests/benchmark/` 实测填入 | 待同机 `.agents/tests/benchmark/` 实测填入 (目标: 混合负载热块命中率显著提升, 批写吞吐 `>=` 基线, P999 毛刺显著收敛) |
| **4. 架构与代码精简度** | 组件 DAG 清晰度, 内存安全红线 (`#![forbid(unsafe_code)]`, 零全局可变单例, 非测试代码零 `unwrap`/`expect`/`panic`), 单文件 `<= 800` 行与核心源码总量 | 含裸指针 `unsafe` 与全局可变静态映射; 非集群内核源码 `20,887` 行 | 8 组件严格无环 DAG; 全仓零 `unsafe` 与零全局可变单例; 核心源码收敛至 `<= 16,000` 行 (含新增多 CF 与 `MergeOperator`) |
