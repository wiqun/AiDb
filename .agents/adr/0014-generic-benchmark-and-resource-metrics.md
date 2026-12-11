---
status: Superseded
date: 2026-11-30
components: [tests]
related: [0013-benchmark-alignment-and-harness]
supersedes:
superseded_by: 0015-blackbox-db-bench-and-python-orchestrator
reason:
---

# ADR-0014: 通用标准基准扩展, 分级执行与半可压缩载荷对齐

## 1. 问题与背景

仅靠少量业务场景与单轮串行跑分在全面评估 LSM-Tree 存储引擎时存在四类盲区与测量偏差:
1. 缺少业界通用的读写混合与稳态覆盖写负载 (`readwhilewriting`, `overwrite`, `YCSB-A`, `YCSB-E` 短范围扫描), 难以验证后台持续 Flush/Compaction 期间的前台读尾延迟与多层压实写放大;
2. 使用全同常量字节 `vec![0x..; len]` 测压缩导致 LZ4 压缩比失真到极限水平, 无法体现真实业务半可压缩数据的 I/O 与解压 CPU 开销;
3. 小规模短跑未汇报写放大 (`WriteAmplification`) 与空间放大 (`SpaceAmplification`), 而把多场景跑在同一短生命周期进程内记录累计 `RSS` 会造成后跑场景数值虚高;
4. 单轮串行先跑完一引擎再跑另一引擎易受热机与 OS Page Cache 漂移干扰, 且缺少介于冒烟与完整 3 轮之间的日常全量快速回归档位 (`dev`).

## 2. 最终决策

在保持业务专项基准完全兼容的基础上, 扩展通用标准基准与分级高精度采集体系:

1. **采用双分组与双轨命名 (`generic` 11 项 + `business` 7 项)**:
   - 文档与报告展示 `[PG] 中文语义名` / `[PB] 中文语义名`; 代码与 CLI `--scenario` 过滤统一采用无前缀 `snake_case` (`write_*`, `read_*`, `read_while_writing`, `overwrite_steady`, `ycsb_a_mixed`, `ycsb_e_seekrandom`, `scan_hotget`, `tombstone_*`, `hot_counter_*`, `bulk_*`);
   - 实测报告在测试标准定型前按协作流程输出至 `.gitignore` 隔离的 `issues/reports/`, 不在源码库内固化 `REPORT.md`.
2. **真实半可压缩载荷与压缩开关**:
   - 新增 `make_compressible_value(seed, len)` 生成每 64B 块前 32B 伪随机, 后 32B 重复模板的半可压缩载荷 (LZ4 ~`1.8x~2.5x`), 并提供 `--compression lz4|none|both` 支持压缩对照;
   - 在 `RocksDB` 适配器显式设置 `set_use_fsync(false)` 对齐 `fdatasync`, 并在 macOS 如实披露 `librocksdb-sys` 缺失 `HAVE_FULLFSYNC` 的差异.
3. **分级 Profile, Safe Rust 放大采集与多轮交错中位数**:
   - 提供 `--profile quick|dev|full` (默认 `dev`: 全量数据集 + 5s 定时负载 + `1` 轮; `full`: 全量 + 15s + `3` 轮奇偶交错取 `QPS` 中位数);
   - 联合 `wal_written_bytes`, `flush_written_bytes` 与 `compaction_written_bytes` 计算 `WriteAmplification`, 遍历数据目录统计物理字节计算 `SpaceAmplification` (`hot_counter_*` 未刷盘热点场景不报假 `SA`, `read_miss_bloom` 不报假 `MB/s`); 严守 `#![forbid(unsafe_code)]`, 仅在 Linux 采集 `CPU us/op`, 移除同进程累计 `RSS` 噪声.

## 3. 否决的备选方案

- **备选方案 A: 通过 `unsafe libc::getrusage` 采集进程资源**:
  - **放弃原因**: 违反黑盒测试包 `#![forbid(unsafe_code)]` 安全红线, 且新增 `libc` 直接依赖.
- **备选方案 B: 立即引入 Prometheus + Grafana 监控体系**:
  - **放弃原因**: `AiDb` 为短生命周期嵌入式库基准进程, 常驻监控栈过重; 监控体系在 `AiKv` 服务端阶段统一搭建更合理.

## 4. 影响与妥协代价

- **获得收益**: 基准同时覆盖业务特征与业界通用标准负载, 半可压缩载荷与分级 Profile 兼顾日常迭代速度 (`~40~50s`) 与终验统计严谨性 (`--profile full`).
- **妥协与限制**: `--profile full` (`--rounds 3`) 双引擎全跑耗时约 4~6 分钟, 日常开发默认使用 `--profile dev`.
