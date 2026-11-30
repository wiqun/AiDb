# 性能基准测试

本目录存放面向业界通用标准 (`generic`, `[PG]`) 与业务专项 (`business`, `[PB]`) 的 `AiDb` vs `RocksDB` 同机同参数性能基准套件 (`harness = false` + `hdrhistogram`). 过程报告统一存放于 gitignored 的 `issues/reports/<Env>-<MMDD>-<NN>.md`, 各机里程碑基线常驻于 `issues/perf/baseline/BASELINE-<Env>.md` (仅经明确确认手动更新, 不入库).

## 1. 前置环境检查与公平对齐口径

- **依赖检查**: 本机需具备 `libclang` (Linux 为 `libclang-dev`, macOS 可使用 CommandLineTools) 以编译 `rocksdb` 后端;
- **载荷与公平对齐**: 全场景统一使用每 64B 半可压缩结构化载荷 (`make_compressible_value`, `Lz4` 压缩比 ~`1.8x~2.5x`, 支持 `--compression lz4|none|both`), 禁用 `RowCache`, 显式注入 `16 MiB` `BlockCache`, `block_size = 4 KiB`, `bloom_false_positive_rate = 0.01`, `write_buffer_size = 16 MiB`;
- **macOS `sync=true` 披露**: Linux 下双引擎统一 `fdatasync` (`set_use_fsync(false)`); macOS 下 `librocksdb-sys` 未启用 `HAVE_FULLFSYNC`, 因此 `RocksDB` `sync=true` 走 `fdatasync` 而 Rust `std::fs::File::sync_data` 走 `F_FULLFSYNC`, 报告中已如实披露;
- **分级 Profile 与预热**: 支持 `--profile quick` (1/5 规模/2s, `1` 轮冒烟), `--profile dev` (默认, 全量数据集/5s, `1` 轮快速回归) 与 `--profile full` (全量数据集/15s, `3` 轮奇偶交错取 `QPS` 中位数).

## 2. 执行命令

```sh
cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile dev
cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile full --suite all
cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile quick --suite all
cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile dev --scenario read_cold --compression both
cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite -- --profile dev --scenario write_seq --engine aidb
uv run python .agents/tests/benchmark/render_charts.py issues/reports/<Env>-<MMDD>-<NN>.md
```

## 3. 通用标准基准清单 (`--suite generic`, 11 项)

| 场景名称 | 被测引擎功能 | 对应应用场景 | 负载模型与规模 (`dev` / `full`) | 核心观测指标 |
| :--- | :--- | :--- | :--- | :--- |
| `[PG] 单线程顺序写` | 单线程顺序写与 `WAL`/`MemTable` 追加 | 顺序日志写入与批量初始化入库 | 单线程顺序写 `40K x 280B` (`sync=false`) | QPS, MB/s, P50/P99/P999, `WA`, `SA` |
| `[PG] 单线程随机写` | 单线程随机写与 `MemTable` 跳表插入 | 离散主键随机更新写入 | 单线程随机写 `40K x 280B` (`sync=false`) | QPS, MB/s, P50/P99/P999, `WA`, `SA` |
| `[PG] 并发组提交写 (异步)` | `WriteThread` 并发写组聚合吞吐 (`sync=false`) | 高并发异步批量写入管线 | `8t x 2K batches x 8 ops` (`280B/op`, `sync=false`) | QPS, MB/s, P50/P99/P999, `WA`, `SA` |
| `[PG] 并发组提交写 (强同步)` | `WriteThread` 并发写组与 `WAL` `fsync` 落盘 | 强持久语义并发事务提交 | `8t x 250 batches x 8 ops` (`280B/op`, `sync=true`) | QPS, MB/s, P50/P99/P999, `WA`, `SA` |
| `[PG] 1% 热点并发点查` | `BlockCache` 高并发分片热点命中 | 高频热 Key 在线点查 (`1%` 热点) | `80K x 512B`, `4t x 30K` 查询 `1%` 热点键 | QPS, MB/s, P50/P99/P999, `BlockCache` 命中率 |
| `[PG] 全库冷键随机点查` | `SSTable` 索引二分与数据块冷读/解压 | 缓存未命中下的全库随机点查 | `80K x 512B`, `4t x 30K` 全量随机键查询 | QPS, MB/s, P50/P99/P999, `BlockCache` 命中率 |
| `[PG] 缺失键 Bloom 过滤点查` | `BlockedBloom` 负查短路拦截 | 不存在键高频查询防缓存穿透 | `80K x 512B`, `4t x 30K` `100%` 缺失键查询 | QPS, P50/P99/P999 |
| `[PG] 边写边读 Zipfian 并发` | 后台写/Flush/Compaction 与前台读并发隔离 | 读写混合在线服务 (`db_bench readwhilewriting`) | `100K x 512B`, `1` 持续写 + `4` Zipfian (`0.99`) 读 (`5s`/`15s`) | 读 QPS, P99/P999 尾延迟, `WA`, 后台写速率 |
| `[PG] 4x 稳态随机覆写压实` | 多轮 Flush 与多层 Leveled Compaction 稳态吞吐 | 持续覆写更新密集型负载 (`db_bench overwrite`) | `64K x 1 KiB`, `4` 线程随机覆写 `4x` 数据集 (`256K` 次 ≈ `268 MB`) | 稳态吞吐, 尾延迟, `WA`, `SA` |
| `[PG] YCSB-A 读写均衡混合` | Zipfian 热点分布下的读写均衡并发控制 | 典型 KV 在线事务混合负载 (YCSB Workload A) | `100K x 512B`, `4t` 按 Zipfian (`0.99`) `50%` `get` / `50%` `put` (`5s`/`15s`) | 混合 QPS, P50/P99/P999, `WA` |
| `[PG] YCSB-E 短范围扫描` | `Iterator::seek` 定位与短范围连续迭代 | 范围查询, `ZRANGE`/`HSCAN` 扫描 (YCSB Workload E) | `100K x 512B`, `4t` `95%` Zipfian `seek` 扫 `10~50` 条 + `5%` 插入 (`5s`/`15s`) | 扫描 QPS, P99/P999 尾延迟, 命中率 |

## 4. 业务专项基准清单 (`--suite business`, 7 项)

| 场景名称 | 被测引擎功能 | 对应应用场景 | 负载模型与规模 | 核心观测指标 |
| :--- | :--- | :--- | :--- | :--- |
| `[PB] 混扫抗污染热点点查` | `BlockCache` 冷热双段抗扫描污染隔离 | 全库大块巡检/状态表扫描伴随前台热点点查 | `4K x 16 KiB`, `1` 后台全扫 (`fill_cache=true`) + `4t x 15K` `5%` 热点点查 | 热点 QPS/P99, Total/Data 命中率, 扫速 |
| `[PB] 高墓碑自然稳态全扫` | 高墓碑密度自动触发压实与多墓碑迭代跳过 | 高频 `DEL`/`ZREM`/`LTRIM` 队列自然稳态扫描 | `60K x 256B` 删 `80%` (含 `DeleteRange`), 未手动压实执行 `15` 次全扫 | 扫描 QPS, P50/P99, `SA` |
| `[PB] 高墓碑压实后纯扫描` | 显式 `compact_range` 彻底清理墓碑后的纯扫描 | 离线或低峰期手动全量压实后的范围扫描加速比 | 承接自然稳态执行 `compact_range` 后再执行 `15` 次全扫 | 扫描 QPS, 相对自然稳态加速比, `SA` |
| `[PB] 热点计数器 Merge 累加` | `MergeOperator` 无锁盲写追加与读/压实期折叠 | 热点 `INCR`/`HINCRBY`/`ZINCRBY` 高并发计数 | `64` 热点 `i64` 键, `8t x 8K` 次 `merge` 盲写累加 | 吞吐 QPS, P99/P999 尾延迟, `WA` |
| `[PB] 热点计数器互斥 RMW 对照` | 应用层互斥锁 `Read-Modify-Write` 基线对照 | 传统分键互斥锁加读改写实现计数累加对照 | `64` 热点 `i64` 键, `8t x 8K` 次 `Mutex + get + put` | 吞吐 QPS, P99/P999 尾延迟, `WA` |
| `[PB] 离线外部 SST 零重写导入` | `SstFileWriter + ingest_external_file` 零重写挂载 | 离线数据回灌与分片迁移 (降低前台读抖动) | 导入 `80K x 1 KiB` 外部 SST + `1t` 并发热点读 (`500 x 1 KiB`) | 导入 MB/s, 耗时, 前台读 P50/P99/P999 |
| `[PB] 在线 WriteBatch 批量导入对照` | 在线 `WriteBatch` 批量写入与前台读干扰基线 | 常规在线批量回灌写入对照 | `WriteBatch` 写入 `80K x 1 KiB` + `1t` 并发热点读 (`500 x 1 KiB`) | 导入 MB/s, 耗时, 前台读 P50/P99/P999, `WA` |
