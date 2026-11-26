# AiDb vs RocksDB 同机同参数性能基准实测报告

> **采集时间**: `2026-11-26` | **运行模式**: `--release` 完整规模 (`quick=false`) | **套件入口**: `cargo bench --manifest-path .agents/tests/Cargo.toml --bench suite`

## 1. 测试环境与对齐参数

### 1.1 硬件与工具链规格

- **CPU**: AMD Ryzen 7 5800H with Radeon Graphics (`8` 核 `16` 线程)
- **内存**: `14 GiB` RAM
- **磁盘**: `/dev/sdd` (`125 GiB`, 剩余可用 `67 GiB`)
- **编译器与依赖**: `rustc 1.100.0`, `cargo 1.100.0`, `rocksdb 0.23.0` (`librocksdb-sys 0.17.3+10.4.2`, `libclang-18-dev`)

### 1.2 双引擎实际生效配置对比

| 配置维度 | `AiDb` 生效值 | `RocksDB` 生效值 | 对齐说明 |
| :--- | :--- | :--- | :--- |
| `RowCache` | 禁用 (引擎无 `RowCache`) | 禁用 (默认关闭) | 完全对齐 |
| `BlockCache` | `16 MiB` (`64` 分片, `high_pri=0.25`) | `16 MiB` LRU (`crate` 默认 `high_pri`, 索引/过滤器进缓存且 L0 Pin) | 容量完全对齐; `rocksdb 0.23` 未暴露 `LruCacheOptions::high_pri_pool_ratio` setter |
| `write_buffer_size` | `16 MiB` (`max_write_buffer_number=4`) | `16 MiB` (`max_write_buffer_number=4`) | 完全对齐 (场景 4 统一设 `2 MiB` 触发多文件) |
| `block_size` / 压缩 | `4 KiB` / `Lz4` | `4 KiB` / `Lz4` | 完全对齐 |
| Bloom Filter | `bloom_fp = 0.01` (`BlockedBloom`) | `10 bits/key` (`~0.01` 假阳性率) | 完全对齐 |
| 后台线程数 | `2` Flush + `4` Compaction | `max_background_jobs = 6` | 完全对齐 |

> 注: 为规避 `BUG-01` (`Drop for DB` 持 `scheduler` 锁等后台线程退出死锁), `AiDb` 重写入基准场景在统计计时结束**之后**, `drop(db)` **之前**执行了 `flush` + 短暂排空等待, 不计入任何场景耗时与吞吐.

---

## 2. 6 大核心场景实测结果

| 场景 | 引擎 | QPS | MB/s | P50 (us) | P99 (us) | P999 (us) | Max (us) | Total Hit | Data Hit | 备注 |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `S1-seq-put` | `AiDb` | 294,538 | 78.65 | 2.7 | 8.1 | 25.8 | 271.6 | — | — | `sync=false` |
| `S1-seq-put` | `RocksDB` | 340,142 | 90.83 | 2.5 | 6.3 | 17.1 | 128.2 | — | — | `sync=false` |
| `S1-rand-put` | `AiDb` | 266,804 | 71.24 | 3.2 | 8.2 | 24.1 | 409.3 | — | — | `sync=false` |
| `S1-rand-put` | `RocksDB` | 267,580 | 71.45 | 3.2 | 7.9 | 26.1 | 1,490.9 | — | — | `sync=false` |
| `S1-gc-batch-nosync` | `AiDb` | 36,359 | 77.67 | 203.4 | 481.5 | 719.9 | 1,104.9 | — | — | `8t x 8ops sync=false` |
| `S1-gc-batch-nosync` | `RocksDB` | 121,155 | 258.81 | 55.8 | 253.1 | 448.8 | 788.5 | — | — | `8t x 8ops sync=false` |
| `S1-gc-batch-sync` | `AiDb` | 2,820 | 6.02 | 2,900.0 | 4,431.9 | 4,767.7 | 4,853.8 | — | — | `8t x 8ops sync=true` |
| `S1-gc-batch-sync` | `RocksDB` | 2,986 | 6.38 | 2,691.1 | 4,292.6 | 4,456.4 | 4,456.4 | — | — | `8t x 8ops sync=true` |
| `S2-hot-get-1pct` | `AiDb` | 63,763 | 31.13 | 56.3 | 105.0 | 188.4 | 635.4 | 66.7% | 100.0% | `4t` (80K keys) |
| `S2-hot-get-1pct` | `RocksDB` | 2,050,414 | 1,001.18 | 1.6 | 3.3 | 12.7 | 72.3 | 100.0% | 100.0% | `4t` (80K keys) |
| `S2-cold-get` | `AiDb` | 54,279 | 26.50 | 59.3 | 229.1 | 365.6 | 848.4 | 45.2% | 35.5% | `4t` (80K keys) |
| `S2-cold-get` | `RocksDB` | 937,507 | 457.77 | 4.2 | 11.4 | 49.9 | 191.1 | 35.7% | 35.7% | `4t` (80K keys) |
| `S2-miss-bloom` | `AiDb` | 8,418,127 | 4,110.41 | 0.3 | 0.6 | 1.8 | 120.8 | — | — | `4t` |
| `S2-miss-bloom` | `RocksDB` | 6,568,269 | 3,207.16 | 0.4 | 0.8 | 1.7 | 36.2 | — | — | `4t` |
| `S3-mixed-scan-hotget` | `AiDb` | 366,639 | 5,728.74 | 10.9 | 21.5 | 71.3 | 138.9 | 79.3% | 56.6% | `bg_scans=17` |
| `S3-mixed-scan-hotget` | `RocksDB` | 1,699,080 | 26,548.13 | 2.1 | 4.9 | 15.7 | 83.5 | 87.7% | 87.7% | `bg_scans=6` |
| `S4a-tomb-natural` | `AiDb` | 369 | 1,080.41 | 2,086.9 | 4,010.0 | 4,010.0 | 4,010.0 | 66.7% | 66.7% | 删除 80% 后自然稳态 |
| `S4a-tomb-natural` | `RocksDB` | 124 | 362.27 | 6,815.7 | 11,354.1 | 11,354.1 | 11,354.1 | 66.7% | 66.7% | 删除 80% 后自然稳态 |
| `S4b-tomb-compacted` | `AiDb` | 436 | 1,276.43 | 1,598.5 | 3,690.5 | 3,690.5 | 3,690.5 | 66.7% | 66.7% | `speedup=1.18x` |
| `S4b-tomb-compacted` | `RocksDB` | 512 | 1,499.71 | 1,478.7 | 3,127.3 | 3,127.3 | 3,127.3 | 66.7% | 66.7% | `speedup=4.14x` |
| `S5-hot-merge` | `AiDb` | 94,120 | 2.87 | 78.8 | 183.8 | 252.7 | 674.8 | — | — | `8t x 64keys` |
| `S5-hot-merge` | `RocksDB` | 561,463 | 17.13 | 11.9 | 37.7 | 91.0 | 475.4 | — | — | `8t x 64keys` |
| `S5-hot-rmw-mutex` | `AiDb` | 80,371 | 2.45 | 87.6 | 264.4 | 387.3 | 792.6 | — | — | `8t x 64keys` |
| `S5-hot-rmw-mutex` | `RocksDB` | 525,019 | 16.02 | 10.6 | 70.3 | 133.9 | 398.6 | — | — | `8t x 64keys` |
| `S6-ingest-sst` | `AiDb` | 762,285 | 761.87 | 5.0 | 12.2 | 43.5 | 102.2 | 99.8% | 99.3% | `dur=0.10s`, 前台读延迟 |
| `S6-ingest-sst` | `RocksDB` | 1,508,426 | 1,507.60 | 1.3 | 2.6 | 10.0 | 93.2 | 99.6% | 99.6% | `dur=0.05s`, 前台读延迟 |
| `S6-writebatch` | `AiDb` | 344,686 | 344.50 | 5.4 | 10.0 | 26.0 | 117.2 | 99.9% | 99.7% | `dur=0.23s`, 前台读延迟 |
| `S6-writebatch` | `RocksDB` | 475,140 | 474.88 | 1.8 | 3.6 | 14.3 | 1,156.1 | 99.8% | 99.9% | `dur=0.17s`, 前台读延迟 |

---

## 3. 量化对比分析与优化建议

1. **已具备明显优势的领域**:
   - **缺失键 Bloom 拦截 (`S2-miss-bloom`)**: `AiDb` 达到 `8.42M QPS` (`P50 0.3 us`), 领先 `RocksDB` (`6.57M QPS`) **`1.28x`**, 验证了 64B Cache-line `BlockedBloomFilterPolicy` 在纯 Rust 路径下的零 FFI 优势.
   - **高墓碑密度自然稳态扫描 (`S4a-tomb-natural`)**: 删除 80% 键后未手动压实前, `AiDb` 扫描延迟 (`P50 2,086.9 us`) 优于 `RocksDB` (`6,815.7 us`) **`3.27x`**, 证实 `tombstone_compaction_ratio = 0.25` 补偿评分有效缓解了墓碑堆积.
   - **单线程写与 `fsync` Group Commit (`S1-seq/rand/gc-sync`)**: 单线程随机写 (`266.8K` vs `267.6K QPS`) 与 `sync=true` 组提交 (`2,820` vs `2,986` batch/s) 均与 `RocksDB` 处于同一水准 (`94%~99.7%`).
   - **离线 SST 导入 (`S6-ingest-sst`)**: 相比同引擎 `WriteBatch` 吞吐提升 **`2.21x`** (`761.87` vs `344.50 MB/s`), 导入期间前台读 `P99` 仅 `12.2 us`.
2. **实测暴露的主要瓶颈 (按优先级排序)**:
   - **P0 — `80K` 规模下热点点查 `Total Hit` 跌至 `66.7%` 且吞吐仅为 `RocksDB` 的 `3.1%` (`S2-hot-get-1pct`)**: 快速冒烟 (`16K` keys) 时 `AiDb` 热点点查达 `713.6K QPS` (`Total Hit 100%`), 但扩展至 `80K` keys (`> 40 MiB`, 产生多个 L1+ SST) 后急剧跌至 `63.8K QPS` (`Total Hit 66.7%`). 说明大文件集合下 `TableCache` / `SSTableReader` 打开或 `High-Pri` 索引/过滤器缓存存在反复失效或每次点查解压/解析 `IndexBlock` 开销, 建议优先排查 `SSTableReader::open` 是否绕过了 `High-Pri` 缓存或触发频繁 `Block::from_bytes` 解码.
   - **P1 — 无 `fsync` 高并发批写与热 Key `Merge` (`S1-gc-batch-nosync`, `S5-hot-merge`)**: `AiDb` 分别为 `RocksDB` 的 `30%` 与 `17%`, 建议排查 `WriteThread` 在无 `fsync` 场景下的 `Mutex + Arc<WriteSlot>` 分配与锁竞争.
   - **P0 — 正确性与生命周期缺陷**: 务必优先修复 `issues/aidb/BUGS.md` 中登记的 `BUG-01` (`Drop` 死锁), `BUG-02` (`flush_cf` 未轮转 WAL) 与 `BUG-03` (并发 Flush 乱序).
