---
status: Accepted
date: 2026-12-18
components: [common, cache, sstable, compaction, db]
related: [0006-superversion-cache-and-group-commit, 0007-compaction-merge-and-write-stall, 0017-direct-superversion-readers-and-zero-copy-iter]
supersedes:
superseded_by:
reason:
---

# ADR-0019: 文件系统批量读原语与外置 Direct I/O / io_uring 适配层

## 1. 问题与背景

`AiDb` 当前默认 `PosixFs` 经标准缓冲 `pread`/`write` 访问磁盘, 并额外维护用户态 `BlockCache`. 在 `AiKv` 的 `2C/2G` 容器目标下存在两类结构性问题:

1. **双重缓存与内存不可控**: 同一 SST 数据同时占用内核 Page Cache 与用户态 `BlockCache`, 在 cgroup 内存统计下形成重复占用与不可控页回收抖动;
2. **读并发原语缺失**: `RandomAccessFile` 只有单次 `read_exact_at`, 点查解码, 多路归并扫描与压实预读只能逐块同步阻塞读; 即使底层设备支持高队列深度, 也无法在单次调用内聚合批量读请求.

同时存在必须遵守的边界:

- `AiDb` 全仓 `#![forbid(unsafe_code)]` 且纯同步, 不允许引入 `tokio` 或直接把平台 `unsafe` 系统调用写入核心组件;
- `FileSystem` Trait 已可通过 `DbOptions::fs` 注入, 但缺少批量读契约, `FaultFs` 也需要可验证的故障注入面;
- `O_DIRECT` 要求缓冲区, 偏移与长度按逻辑扇区对齐, 现有 `SSTable` 块含 `5 B` Trailer 且块大小常为 `4 KiB`, 直接对齐读取会带来跨页放大;
- 容器文件系统 (如 `overlayfs`, `tmpfs`) 可能不支持 `O_DIRECT`, 必须保留可检测降级路径.

## 2. 最终决策

1. **核心只扩展安全 Trait 原语**:
   - 为 `RandomAccessFile` 增加批量读原语 (`read_multi_at`), 返回由调用方持有所有权的 `Bytes` 结果或等价安全缓冲区描述, 默认实现逐项回退现有 `read_exact_at`;
   - 保留现有单块接口; 为 `FileSystem` 预留跨文件批量入口 (默认按文件分组调用文件级批量读), 允许适配器在单次提交中覆盖多文件请求;
   - `FaultFs` 必须代理批量读并支持按请求注入部分失败, 损坏与越界, 保持与现有故障注入测试一致的确定性.
2. **读路径真正批量消费原语**:
   - `multi_get_pinned_cf` 在 `BlockCache` 未命中时收集数据块读取请求并批量提交;
   - `SSTableIterator` 前向预读, 压实输入与 Blob 取回使用同一批量原语;
   - 结果仍走原有校验 (先验 CRC32C 再解压) 与 `BlockCache` 语义, 不因批量读跳过损坏检测.
3. **外置适配器 crate**:
   - 新增独立外置 crate (`aidb-io`) 承载平台相关实现, 依赖 `AiDb` 公共 Trait, 不在 `AiDb` 核心仓内破坏 `#![forbid(unsafe_code)]` 与无平台依赖约束;
   - 提供 `DirectIoFs` 与 `IoUringFs`: 对齐缓冲管理, 偏移/长度对齐读取或尾块回退, 批量提交与可配置队列深度; 打开失败或不支持 `O_DIRECT` 时降级 `PosixFs`;
   - WAL 与 Manifest 的持久化语义保持不变 (`sync_data`/`sync_all` 不被弱化); 第一阶段仅对不可变 SST 读启用 Direct I/O, WAL 写入直通与更多文件类别需独立基准验证后再开放.
4. **跨仓接入与验收**:
   - `AiKv` `StorageConfig` 暴露 I/O 后端选择与队列深度等参数, 经 `DbOptions::fs` 注入 `DataDB` 与 `RaftLogDB`; 可选依赖与 Linux target gate 保持默认构建可移植;
   - 指标与 `INFO` 暴露当前 I/O 后端, 批量读次数, 回退次数与读放大情况;
   - 基准必须对照 `2C/2G` 容器下 cgroup 内存, 随机读/点查, 范围扫描与压实吞吐, 并覆盖 `overlayfs` 降级测试; 默认后端在证据充分前仍为 `PosixFs`;
   - 评估并记录块对齐/块大小方案 (`4 KiB` 块跨扇区放大与对齐填充或 `8 KiB` 块的权衡), 不盲目假设 `O_DIRECT` 一定更快.

## 3. 否决的备选方案

- **备选方案 A: 在 `AiDb` 核心内使用 `unsafe` 直接实现 `O_DIRECT` 与 io_uring**:
  - **放弃原因**: 直接违反全仓 `#![forbid(unsafe_code)]` 与纯可移植同步内核边界; 平台差异与错误回滚风险污染核心存储引擎.
- **备选方案 B: 在 `AiDb` 核心引入 `tokio` / `tokio-uring`**:
  - **放弃原因**: 破坏纯同步零运行时耦合承诺, 强制所有上层调用方绑定异步运行时, 也违背 `FileSystem` 同步 Trait 的调用模型.
- **备选方案 C: 仅让上层线程池并发调用同步 `pread` 模拟高队列深度**:
  - **放弃原因**: 无法消除 Page Cache 双重缓存, 系统调用次数与线程切换成本高, 且不能把同一次 `multi_get`/扫描的块读聚合为单次批量提交.
- **备选方案 D: 直接让 `PosixFs` 默认强制 `O_DIRECT` 且不做对齐处理**:
  - **放弃原因**: 会因对齐错误失败或产生显著跨扇区读放大, 在不支持 `O_DIRECT` 的文件系统上不可用, 对小块随机读可能造成性能回退.
- **备选方案 E: 只提供外置 `FileSystem` 而核心不提供批量读原语**:
  - **放弃原因**: 上层仍逐块调用, 无法释放队列深度与批量提交收益, 也会导致每个调用方重复实现预读编排.

## 4. 影响与妥协代价

- **正面收益**: 消除 SST 读路径的 Page Cache 与用户态缓存重复占用, 使 `2C/2G` 容器内存更可预测; 批量读可提高多路点查, 扫描预读与压实的设备队列利用率; 核心仓继续保持全 Safe Rust.
- **妥协与限制**: 对齐读可能带来读放大与一次额外拷贝; 适配器 crate 增加平台维护, 依赖与测试矩阵; 无 Page Cache 兜底后必须合理配置 `BlockCache`, 否则扫描/冷读可能回退; 需要真实基准与降级验证后才能调整默认后端.

## 5. 实施进展

- **已落地 (T2)**:
  - `PosixRandomAccessFile::read_multi_at` 增加单请求与同文件有序连续/重叠快路径, 保持排序合并与合并组失败逐项回退; `FileSystem::read_multi_at` 增加单请求与同文件聚合快路径.
  - `SSTableReader::get_batched`/`get_batched_prepared` 与 `reader_batch` 模块将 `BlockCache` 未命中路径收集为 `SstPreparedPoint`, `DataBlockReadBatch` 对小块 pending/result 采用线性去重与查找并在大块切换哈希索引, 解码经 `decode_raw_block_owned` 对未压缩载荷零拷贝复用已读 `Bytes`.
  - `BatchedLookupCursor` + `batch_lookup` 模块在缺块时保存候选与计划, 批量读回后用 `resume_batched_lookup` 直接定位已加载 `LevelReaderTable` 槽位续查; `Posix` 扫描预读按有序 `ReadSpan` 一次连续读取, `SeqReadahead` 使用有序 `VecDeque` 与可复用 span 缓冲, 压实输入共享同一预读路径.
  - `FaultFs` 与 `RecordingFs` 白盒覆盖损坏, 越界, 部分失败与批量跨度断言; AiDb 白盒 219 项通过, clippy/fmt/docs 门禁通过.
- **稳定复测结论 (T2, 116, 2026-12-22)**:
  - 固定快照单机 `2C/2G`, `block_cache_bytes=4MiB`, `cpuset 0-1`, 负载 `12-23`, `perf stat -p server_pid -e instructions:u,instructions:k,cycles:u,task-clock` 交叉顺序 2 轮. 用户态指令数: `get_1k_p1 +0.34%`, `hmget_p1 +1.62%`, `zrangebyscore_p1 +0.21%`, `hgetall_p1 +1.45%`, `get_1k_p16 +0.59%`, `zscore_p1 +0.57%`, 写 `set_1k_p1 -0.87%`; 优化后开销显著收敛但默认同步 `PosixFs` 仍无稳定正收益.
  - QPS 受 116 非隔离 host 波动影响约 `±10-20%`, `PosixFs` 同步 `pread` 无法提供高队列深度收益; T2 标记 `Blocked`, 保留低开销实现供 T6 复用.
- **已落地 (T6, 2026-12-22)**:
  - 新增外置 `aidb-io` crate: `DirectIoFs` 对 `.sst` 只读句柄尝试 `O_DIRECT`, 按 `STATX_DIOALIGN` 自动探测对齐 (无法探测时回退 `4096 B`), 以有界对齐缓冲池与连续/重叠区间合并执行单文件批量读; 打开失败或读返回 `EINVAL`/`EOPNOTSUPP` 时逐文件降级缓冲读并累计统计.
  - `IoUringFs` 在 Direct I/O 之上实现最小同步 `io_uring` 封装, 单 ring 批量提交 `IORING_OP_READ`, 支持可配置队列深度与跨适配器打开的多个 SST 文件聚合; `io_uring_setup` 失败时降级同步路径并计入 `io_uring_fallbacks`; 跨文件请求顺序与逐项错误隔离由注册表与结果映射保持.
  - `AiKv` 新增 `IoBackend` (`posix` 默认, `direct`, `io_uring`), `io_queue_depth`, `io_alignment_bytes` 配置与 `IoRuntime` 装配, 经 `DbOptions::fs` 同一实例注入 `DataDB` 与 `RaftLogDB`; `INFO # AiDb` 与 `/metrics` 暴露后端, 生效后端, 队列深度, 批量读, 回退与读放大.
  - `aidb-io` 白盒覆盖 Direct/io_uring 精确与批量读, 跨文件顺序/错误隔离, 强制 `O_DIRECT` 打开失败降级与对齐缓冲统计; `AiKv` 白盒覆盖配置边界, 后端装配及 SST `multi_get` 读路径, 全量测试通过.
- **116 评估 (T6, 2026-12-22)**:
  - 固定快照 `86 MiB` (100k 条 `1 KiB` 字符串与 10k 个 10 字段 Hash), 单机 `2C/2G`, `block_cache_bytes=4MiB`, `cpuset 0-1`, 负载 `12-23`, 每次 `drop_caches` 后 `redis-benchmark` 运行 GET 1KB P1, HMGET x10 P1, GET 1KB P16 各 2 轮.
  - cgroup 内存 (P16 后): `posix` 约 `119.2-119.9 MiB` (其中 `file` 约 `99.4 MiB`), `direct` 约 `31.6-32.4 MiB` (`file` 约 `9.9-10.0 MiB`), `io_uring` 约 `32.0-32.4 MiB`; 约 `-73%` cgroup 内存与 `-90%` 文件缓存占用.
  - 对齐读放大: ext4 自动探测 `512 B` 对齐时 `aligned/requested = 1.168x`; 显式 `4096 B` 对齐时 `2.335x` (4 KiB 数据块加 5B trailer 跨越对齐边界); 因此保留自动探测与 4 KiB 块格式, 不引入 8 KiB 块重排, 显式配置仍可覆盖.
  - 吞吐/P99: GET 1KB P1 `posix 29215 QPS/p99 20.2ms`, `direct 6343/p99 26.4ms`, `io_uring 6429/p99 25.6ms`; HMGET x10 P1 `posix 34703/p99 8.2ms`, `direct 8579/p99 22.0ms`, 实际 `io_uring 7319/p99 27.9ms`; GET P16 `posix 138549/p99 10.5ms`, `direct 10099/p99 124.9ms`, 实际 `io_uring 9865/p99 131.3ms`.
  - 默认 Docker seccomp 阻止 `io_uring_setup` 时 `io_uring_fallbacks=1`, 有效后端降级为 `direct_sync`, 数据读取正确; 使用 `seccomp=unconfined` 时有效后端为 `io_uring`, 记录约 `31775` 批/`32352` 请求跨度, 但在该小工作集上相对同步 Direct 无吞吐提升.
  - 结论: Direct I/O 明显降低 cgroup 文件缓存与总内存, 但 `86 MiB` 工作集在 2G 容器中可被 Page Cache 承载, 读吞吐与 P99 明显回退; 部署模板与二进制默认继续使用 `PosixFs`, `direct`/`io_uring` 仅作为显式配置; T2 保持 `Blocked`; 后续仅在 Page Cache/内存压力主导的负载上评估默认启用, 当前不调整 T2 验收口径.
