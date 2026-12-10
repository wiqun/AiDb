---
status: Accepted
date: 2026-12-10
components: [tests]
related: []
supersedes: 0012-user-storage-contract, 0013-benchmark-alignment-and-harness, 0014-generic-benchmark-and-resource-metrics
superseded_by:
reason:
---

# ADR-0015: 黑盒回归根仓集成测试与 db_bench + Python 六阶段编排

## 1. 问题与背景

原 `.agents/tests/` 目录内嵌独立 `Cargo.toml`, `src/contract/` 与 `RocksDB` C++ 适配器, 导致每次编译与验收都要额外维护第二套 Rust 工具链并强绑本机 `libclang` 依赖; 同时 `.agents/tests/adr/` 与 `.agents/tests/GLOSSARY.md` 与仓根文档体系形成双轨嵌套. 性能基准方面, 缺少对标 RocksDB 官方 `db_bench` 的 CLI 参数口径与可插拔的「环境检查 -> 灌库 -> 预热 -> 采样 -> 报告 -> 清理」流水线.

## 2. 最终决策

1. **回归根仓 `Cargo.toml` 标准集成测试**:
   - 删除 `.agents/tests/Cargo.toml`, `.agents/tests/src/` 与 `rocksdb` 编译依赖;
   - `functional` 与 `resilience` 直接作为根仓 `[[test]]` 集成测试编译, 仅通过 `aidb::*` 公开接口验收; `sigkill_recovery` 改用自重入 `#[ignore]` 测试入口拉起子进程执行真实 `SIGKILL` 恢复校验.
2. **原生 `db_bench` 执行器 + Python 六阶段编排器**:
   - 在 `bench/db_bench/` 实现对标 RocksDB 官方 `db_bench` 的原生执行器 (`[[example]]`), 保留 `scanhotget`, `tombstonescan`, `hotmerge`, `bulkingest` 业务专项;
   - `.agents/tests/benchmark/` 改为纯 Python 编排器, 统一负责六阶段流水线调度, RocksDB stdout 与 `AiDb` JSON 双格式解析, 本地 `.gitignore` 报告产出 (`reports/<timestamp>-<label>.md` + `reports/raw/<timestamp>-<label>.json`) 及多份结果横向对比 (`compare`).
   - 对比目标 `RocksDB` 的容器化构建与运行包装统一归口至 `ops-tools/databases/rocksdb/`.

## 3. 否决的备选方案

- **备选方案 A: 通过 PyO3 将 `AiDb` 绑定为 Python 扩展后全量使用 Python 发压**:
  - **放弃原因**: Python 循环, GIL 与 FFI 边界开销会淹没嵌入式引擎的微秒级延迟并失真多线程 `WriteGroup` 并发吞吐.
- **备选方案 B: 保留 `.agents/tests/Cargo.toml` 与内嵌 `RocksDB` 适配器**:
  - **放弃原因**: 违背主仓只测自身的边界, 强绑 `libclang` 且增加双套工具链维护成本.

## 4. 影响与妥协代价

- **获得收益**: 彻底消除 `.agents/tests/` 内嵌 Rust 工程与 `libclang` 编译依赖, 决策与术语统一收口仓根, `db_bench` 可与外部 RocksDB 官方 `db_bench` 同口径对照.
- **妥协与限制**: `AiDb` 不支持 `O_DIRECT` 与独立 `wal_dir`, `--bloom_bits` 需换算为 `bloom_false_positive_rate`, 差异在报告中如实披露.
