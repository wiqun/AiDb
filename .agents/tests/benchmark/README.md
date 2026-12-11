# 性能基准测试

本目录提供纯 Python 六阶段可插拔性能编排器 (`Preflight -> Seed -> Warmup -> Measure -> Report -> Cleanup`), 驱动仓内 `bench/db_bench/` (`[[example]]`, 对标 RocksDB 官方 `db_bench` CLI 参数与工作负载) 或外部对照二进制 (如 `ops-tools/databases/rocksdb/`).

- **报告约定**: 每次运行输出至本地 `.gitignore` 忽略目录 `.agents/tests/benchmark/reports/<timestamp>-<label>.md` 与 `reports/raw/<timestamp>-<label>.json`, 支持任意多份 JSON 横向 `compare`.
- **关联决策**: [ADR-0015](../../adr/0015-blackbox-db-bench-and-python-orchestrator.md) (黑盒回归与 `db_bench` + Python 六阶段编排).

## 1. 公平对齐与差异披露

- 默认统一使用 `Lz4` 压缩, `16 MiB` `BlockCache`, `4 KiB` `block_size`, `--bloom_bits=10` (由 `AiDb` 自动换算为近似假阳性率并写入报告披露).
- `AiDb` 的 `PosixFs` 受 `#![forbid(unsafe_code)]` 约束仅走缓冲 I/O; macOS 下 `sync=true` 使用 `F_FULLFSYNC`, 报告中自动如实披露.

## 2. 执行命令

```sh
# 1. 编译 Release 原生 db_bench
cargo build --release --example db_bench

# 2. 查看场景列表与执行六阶段基准 (smoke | generic | business)
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py list --profile generic
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py run --profile smoke --label dev
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py run --profile generic --scenario readrandom,seekrandom --label read-tune

# 3. 复用已有底库 / 保留目录 / 对照外部 RocksDB db_bench / 对比多份报告
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py run --profile generic --db-dir /tmp/aidb_bench --cleanup none --label base
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py run --profile generic --engine rocksdb --engine-bin ../ops-tools/databases/rocksdb/run-db-bench.sh --label rocksdb-ref
uv run --project .agents/tests/benchmark python .agents/tests/benchmark/cli.py compare .agents/tests/benchmark/reports/raw/<ts1>-a.json .agents/tests/benchmark/reports/raw/<ts2>-b.json
```

## 3. 基准场景清单

| 场景名称 | `db_bench` 工作负载 | 说明 |
| :--- | :--- | :--- |
| `[PG] 单线程顺序写` | `fillseq` | 顺序日志写入与 `WAL`/`MemTable` 追加 |
| `[PG] 单线程随机写` | `fillrandom` | 随机主键写入与多层压实 |
| `[PG] 并发批量写` | `fillbatch` | 4 线程 `WriteBatch` 组提交吞吐 |
| `[PG] 稳态随机覆写` | `overwrite` | 多轮 Flush 与 Leveled Compaction 稳态吞吐 |
| `[PG] 全库随机点查` | `readrandom` | `SSTable` 索引二分, 解压与 `BlockCache` 命中 |
| `[PG] 缺失键 Bloom 点查` | `readmissing` | `BlockedBloom` 负查短路拦截 |
| `[PG] 随机范围扫描` | `seekrandom` | `Iterator::seek` 与短范围迭代 |
| `[PG] 边写边读并发` | `readwhilewriting` | 1 持续后台写 + 4 线程并发点查 |
| `[PG] 读写均衡混合` | `readrandomwriterandom` | 50% 读 / 50% 写并发混合负载 |
| `[PB] 混扫抗污染热点点查` | `scanhotget` | 后台 16 KiB 全扫 + 前台 5% 热点点查 |
| `[PB] 高墓碑密度扫描` | `tombstonescan` | 80% 删键/范围墓碑后的多轮全扫 |
| `[PB] 热点 Merge 累加` | `hotmerge` | 64 热点键 8 线程 `MergeOperator` 盲写 |
| `[PB] 外部 SST 零重写导入` | `bulkingest` | `SstFileWriter` + `ingest_external_file` 导入 |

## 4. `raw/*.json` 结构速查与热路径采样

- **顶层字段**: `engine`, `profile`, `label`, `timestamp`, `environment`, `alignment_notes`, `scenarios[]`.
- **单场景字段 (`scenarios[i]`)**: `id`, `metrics` (`ops_per_sec`, `latency_us.{p50,p99,p999}`, `write_amplification`, `space_amplification`, `cache_hit_rate`), `stats_snapshot` (`wal_written_bytes`, `flush_written_bytes`, `compaction_written_bytes`, `flush_count`, `compaction_count`, `disk_bytes`).
- **热点采样**: 优化读写热路径前优先用 `samply` / `perf record` / `xctrace` 采样 `target/release/examples/db_bench` 并配合 `--scenario <id>` 做单场景紧反馈环.
