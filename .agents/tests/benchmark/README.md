# 性能基准测试

本目录存放面向业务负载特征的 `AiDb` vs `RocksDB` 同机同参数性能基准套件 (`harness = false` + `hdrhistogram`), 实测结论沉淀于 [REPORT.md](./REPORT.md).

## 1. 前置环境检查与公平对齐口径

- **依赖检查**: 本机需已安装 `libclang-dev` 以编译 `rocksdb` 后端;
- **公平对齐**: 统一禁用 `RowCache`, 显式注入 `16 MiB` `BlockCache`, `Lz4` 压缩, `block_size = 4 KiB`, `bloom_false_positive_rate = 0.01`, `write_buffer_size = 16 MiB`;
- **预热与清理**: 正式采样前独立完成数据预灌与缓存预热, 统计起止 `EngineStatsSnapshot` 差值并在结束后释放临时目录.

## 2. 执行命令

```sh
cargo bench --manifest-path .agents/tests/Cargo.toml
AIDB_BENCH_QUICK=1 cargo bench --manifest-path .agents/tests/Cargo.toml
cargo bench --manifest-path .agents/tests/Cargo.toml -- --scenario 3 --engine all
```

## 3. 6 大核心基准场景清单

| 场景标识 | 负载模型 | 核心观测指标 |
| :--- | :--- | :--- |
| **`S1`** | 顺序写 / 随机写 / 8 线程 `WriteBatch` Group Commit (`sync=false/true`) | QPS, MB/s, P50/P99/P999 尾延迟 |
| **`S2`** | 1% 热点点查 / 全量冷键点查 / 100% 缺失键 Bloom 点查 | QPS, 尾延迟, `BlockCache` 命中率 |
| **`S3`** | 后台 `16 KiB` 全库扫描 (`fill_cache=true`) + 并发热点点查 | 热点点查 QPS/P99, Total & Data 命中率 |
| **`S4`** | 80% 墓碑密度范围扫描 (自然稳态 vs 手动 `compact_range` 后) | 扫描 QPS, 耗时, 压实加速比 |
| **`S5`** | 8 线程 64 热点 `i64` 计数器 (`MergeOperator` vs `Mutex + RMW`) | 吞吐 QPS, P99/P999 尾延迟 |
| **`S6`** | `SstFileWriter + ingest_external_file` vs `WriteBatch` 导入 | 导入耗时, MB/s, 前台读 P99/P999 抖动 |
