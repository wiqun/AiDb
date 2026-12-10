---
status: Superseded
date: 2026-11-26
components: [tests]
related: [0012-user-storage-contract]
supersedes:
superseded_by: 0015-blackbox-db-bench-and-python-orchestrator
reason:
---

# ADR-0002: 性能基准公平对齐口径与自定义运行器选型

## 1. 问题与背景

`AiDb` 默认 `DB::open()` 不创建 `BlockCache`, 而 `RocksDB` 默认开启 `BlockCache` 且部分统计指标依赖显式开启 `Statistics`. 同时, 传统 `criterion` 微基准侧重单线程均值采样, 难以准确刻画多线程 Group Commit 并发吞吐, P50/P99/P999 尾延迟以及 `BlockCache` 命中率差值.

## 2. 最终决策

1. **公平对齐口径**:
   - 双引擎统一关闭 `RowCache`, 显式注入等容量 `BlockCache` (`16 MiB`, 并尽量对齐 `high_pri_pool_ratio = 0.25` 与索引/过滤器缓存保护);
   - 统一 `Lz4` 压缩, `block_size = 4 KiB`, `bloom_false_positive_rate = 0.01`, 相同 `write_buffer_size = 16 MiB`, 相同 `L0` 触发阈值与后台线程数;
   - 任何因 `rust-rocksdb` C API 封装限制无法 100% 对齐的底层默认值, 必须通过 `active_config_notes()` 采集并在 `REPORT.md` 中如实披露.
2. **自定义基准运行器**:
   - 采用 `[[bench]] harness = false` 结合 `hdrhistogram` 实现 6 大业务场景的独立运行器, 严格分离「预建/预热 -> 正式采样与统计差值 -> 清理」, 支持命令行过滤与快速冒烟开关.
3. **墓碑扫描双阶段评测**:
   - 高墓碑密度场景拆分为「删除后自然稳态扫描」与「手动 `compact_range` 后扫描」两阶段, 既真实反映 `AiDb` 自动墓碑密度触发压实的设计收益, 又公平对比压实后的纯读取效率.

## 3. 否决的备选方案

- **备选方案 A: 使用 `criterion` 编写基准**:
  - **放弃原因**: 难以在同一报告输出多线程并发吞吐, P999 分位延迟与起止 `EngineStatsSnapshot` 缓存命中率差值.
- **备选方案 B: 直接使用两引擎 `Default` 参数跑分**:
  - **放弃原因**: `AiDb` 默认无 `BlockCache` 且默认参数与 `RocksDB` 不一致, 会造成严重失真对比.

## 4. 影响与妥协代价

- **获得收益**: 基准数据同源可复现, 真实反映并发尾延迟与分级缓存抗扫描污染表现.
- **妥协与限制**: 自定义运行器需自行维护预热, 计时与 Markdown 表格输出逻辑, 但代码量可控且更贴合存储引擎评测需求.
