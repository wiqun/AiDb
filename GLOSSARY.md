# 专业术语

本文件定义 `AiDb` 核心领域概念与统一语言. 所有文档, 代码命名, 注释与对话必须严格使用以下术语, 严禁自行发明同义词.

> **边界约束**: 仅写「是什么」及契约边界, 严禁写入内部数据结构, 锁顺序或算法实现细节 (实现细节归 `src/<component>/specs/`).

## 核心概念

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 | 禁用同义词 |
| :--- | :--- | :--- | :--- |
| `UserKey` | 用户键 | 调用方传入的任意字节切片, 按字典序比较大小, 不含内部序列号与类型后缀 | `Key`, `RawKey` |
| `InternalKey` | 内部键 | 由 `UserKey`, `SequenceNumber` 降序编码与 `ValueType` 组成的引擎内部排序键 | `EncodedKey`, `DbKey` |
| `SequenceNumber` | 全局序列号 | 单 `DB` 内单调递增分配的逻辑版本序号 (`< 2^56`), 在全局多 `ColumnFamily` 间共享 | `Seq`, `SeqNo`, `Lsn` |
| `CommittedSequence` | 已提交序列号 | 已完整持久化并对外可见的最大 `SequenceNumber` 上界 | `VisibleSeq`, `LastSeq` |
| `ColumnFamily` | 列族 | 单 `DB` 内的逻辑命名空间隔离单元, 独立拥有内存缓冲, 版本视图, 配置与压实回调; `"default"` (`cf_id = 0`) 为内置不可删列族 | `Table`, `Namespace`, `Cf` |
| `ColumnFamilyHandle` | 列族句柄 | 指向存活 `ColumnFamily` 的外部访问句柄, 用于路由读写与生命周期管理 | `CfHandle`, `TableHandle` |
| `WriteBatch` | 原子写批 | 调用方构造的跨 `ColumnFamily` 原子操作集合 (`Put`, `Delete`, `DeleteRange`, `Merge`) | `Batch`, `TxBatch` |
| `WriteGroup` | 并发写组 | `WriteThread` 在单次 Group Commit 周期内聚合的多个并发 `WriteBatch` 执行单元 | `CommitGroup`, `BatchGroup` |
| `WAL` | 预写日志 | 只追加的磁盘顺序日志文件流, 单 `DB` 共享一条流以保障跨列族原子恢复 | `RedoLog`, `Journal` |
| `LogRecord` | 日志物理分片 | `32 KiB` 分块流中的单个物理帧, 携带 `CRC32C`, 长度与 `Zero`/`Full`/`First`/`Middle`/`Last` 类型 | `WalFrame`, `LogChunk` |
| `BatchRecord` | 批级逻辑记录 | 承载单个 `WriteBatch` 或 `WriteGroup` 全部操作的单条完整逻辑 `WAL` 载荷 | `WalBatch`, `LogicalRecord` |
| `MemTable` | 活跃内存表 | 当前可接收写入的内存缓冲, 仅属于单一 `ColumnFamily` | `WriteBuffer`, `ActiveTable` |
| `ImmutableMemTable` | 不可变内存表 | 已达阈值冻结的只读 `MemTable`, 等待后台 Flush 落盘为 `L0` `SSTable` | `FrozenMem`, `ImmTable` |
| `SSTable` | 静态排序表 | 不可变分层磁盘文件, 全部数据块与元块均携带统一先验 `CRC32C` 校验尾 | `SstFile`, `DataFile` |
| `BlockHandle` | 块句柄 | 描述 `SSTable` 内某个数据块或元块起始偏移与字节长度的定位描述符 | `BlockPtr`, `ChunkMeta` |
| `ExternalSst` | 外部静态表 | 由 `SstFileWriter` 离线生成的 `SequenceNumber = 0` 静态表, 经 `ingest_external_file` 零重写挂载并赋予 `global_seqno` | `IngestFile`, `SideFile` |
| `Tombstone` | 点删除墓碑 | 标记单一 `UserKey` 在指定 `SequenceNumber` 被删除的内部记录 | `DelMarker`, `DeleteFlag` |
| `RangeTombstone` | 范围删除墓碑 | 标记半开区间 `[start, end)` 内全部 `UserKey` 在指定 `SequenceNumber` 被逻辑删除的记录 | `RangeDel`, `SpanDelete` |
| `MergeOperand` | 合并操作数 | 经 `merge` 原语盲写的增量操作载荷, 在读路径或压实期由 `MergeOperator` 折叠 | `MergeDelta`, `PartialOp` |
| `Version` | 层级版本快照 | 某 `ColumnFamily` 在某一时刻各层存活 `SSTable` 元数据列表的不可变集合 | `LevelView`, `FileSet` |
| `VersionEdit` | 版本变更记录 | 描述单次原子元数据变更的增量记录 (增删文件, 列族变更, `log_number`, `next_file_number`, `last_sequence`) | `MetaEdit`, `ManifestOp` |
| `VersionSet` | 版本集合管理器 | 维护全部 `ColumnFamily` 当前 `Version` 与活跃 `Manifest` 写入状态的元数据协调器 | `MetaManager`, `Catalog` |
| `Manifest` | 元数据日志 | 持久化全部 `VersionEdit` 的日志流, 由 `CURRENT` 原子文件指针定位当前活跃文件 | `MetaLog`, `Descriptor` |
| `SuperVersion` | 超级视图 | 某 `ColumnFamily` 原子发布的不可变一致读视图, 聚合活跃与不可变 `MemTable`, `Version` 与范围墓碑视图 | `ReadView`, `DbView` |
| `Snapshot` | 一致性快照 | 锁定创建时刻 `CommittedSequence` 的只读逻辑时间点, 保护对应版本数据不被压实提前丢弃 | `ReadPoint`, `PointInTime` |
| `BlockCache` | 分级块缓存 | 实例可注入的分片并发缓存, 划分 High-Pri Pool (索引/过滤器/范围墓碑) 与 Midpoint LRU Data Pool | `PageCache`, `DataCache` |
| `TableCache` | 文件句柄缓存 | 容量有界的已打开 `SSTable` 文件句柄缓存 | `FdCache`, `FileCache` |
| `WriteBufferManager` | 写缓冲管理器 | 跨 `ColumnFamily` 或跨 `DB` 统计并限制总 `MemTable` 内存占用的配额管理器 | `MemQuota`, `BufferPool` |
| `Compaction` | 后台压实 | 合并多层 `SSTable`, 清理覆盖键/墓碑/过期条目并平衡层间大小的后台任务 | `GcMerge`, `MergeJob` |
| `TrivialMove` | 零重写层提升 | 单文件与目标层无键区间重叠且无需语义过滤时, 仅通过更新 `Manifest` 将文件提升至下一层 | `FastMove`, `MetaMove` |
| `Subcompaction` | 并行子压实 | 将大型 `Compaction` 按键边界切分为多个互不重叠的子区间并行执行 | `SplitCompaction`, `ShardJob` |
| `WriteStall` | 写停顿背压 | 当内存表积压, `L0` 文件过多或待压实字节超限时, 对前台写入施加的限速或阻塞流控状态 | `Backpressure`, `Throttle` |
| `Checkpoint` | 目录级快照 | 通过硬链接与文件复制生成的一致性本地数据目录镜像, 可直接作为独立 `DB` 打开 | `BackupDir`, `CloneDir` |

## 黑盒验收与基准术语

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 | 禁用同义词 |
| :--- | :--- | :--- | :--- |
| `UserStorageContract` | 用户存储契约 | 完全独立于任何存储引擎内部实现与具体 Rust Crate 的外部行为规范, 定义嵌入式 LSM 引擎应兑现的读写, 一致性, 故障恢复与观测语义 | `EngineSpec`, `ApiContract` |
| `CoreContract` | 核心契约 | 用户存储契约的 Layer A 通用子集, 覆盖多列族, 原子写批, 快照, 双向迭代, 区间删除, 标准合并算子, 基础压实过滤, 目录快照, 外部导入, 崩溃恢复与损坏拦截, 要求 `AiDb` 与 `RocksDB` 100% 同码等价通过 | `BaseContract`, `CommonSuite` |
| `ExtensionContract` | 扩展契约 | 用户存储契约的 Layer B 宿主专有子集, 承载上层业务所需的 `CompactionFilter::filter_with_reader`, `CompactionRemovalListener` 与 `MergeOutput::Delete` 等扩展能力 | `HostExt`, `CustomContract` |
| `GoldenOracle` | 黄金标尺 | 在核心契约验证中作为独立对照基准的外部成熟实现 (`RocksDB`) 及并发随机压测中维护预期状态的内存参考模型 (`BTreeMap`) | `RefModel`, `BaselineOracle` |
| `DiskLayout` | 磁盘物理布局 | 测试按公开目录约定发现的 `WAL` 日志与 `SSTable` 数据文件集合, 仅用于黑盒损坏注入与尾部半写模拟, 严禁解析内部私有结构 | `OnDiskFormat`, `RawFiles` |
| `DualPhaseTombstoneBench` | 双阶段墓碑基准 | 针对高墓碑密度场景的两段式评测口径: 先测大量删除后的自然稳态扫描性能, 再测显式 `compact_range` 后的纯扫描性能 | `TombstoneBench`, `TwoStepScan` |

## 核心状态与生命周期

### DB 运行生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Unopened` | 初始态; 调用 `DB::open` 或 `DB::open_cf` 并校验配置后进入 `Recovering` |
| `Recovering` | 持有目录独占 `LOCK`, 校验 `CURRENT` 并回放 `Manifest` 与流式重放 `WAL`; 完成后进入 `Running`, 损坏则报错退出 |
| `Running` | 正常响应前台读写与后台 Flush/Compaction 调度; 收到关闭请求转入 `Closing`, 后台遭遇不可恢复错误转入 `BackgroundError` |
| `BackgroundError` | 只读故障降级态; 锁定首个后台错误并拒绝后续全部前台写入, 保留已有数据只读访问直至关闭 |
| `Closing` | 停止接收新写入并触发优雅排空, 等待后台任务退出后进入 `Closed` |
| `Closed` | 释放目录独占 `LOCK` 与全部资源句柄的终态 |

### MemTable 生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Active` | 当前 `ColumnFamily` 正在接收前台写入的唯一可变内存表; 达 `write_buffer_size` 或触发手动 Flush 时冻结为 `Frozen` |
| `Frozen` | 已冻结的 `ImmutableMemTable`, 只读不可写并排队等待后台 Flush; 开始写出 `L0` `SSTable` 时进入 `Flushing` |
| `Flushing` | 后台 Flush 正在将其内容归并写出为 `L0` `SSTable` 并等待 `Manifest` 提交; 元数据提交成功后进入 `Flushed` |
| `Flushed` | 已持久化至 `L0` 并从新 `SuperVersion` 移除; 当所有在途读视图释放后进入 `Reclaimed` |
| `Reclaimed` | 内存释放并同步扣减 `WriteBufferManager` 用量的终态 |

### ColumnFamily 生命周期

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Active` | 已注册且正常对外提供读写服务的列族; 调用 `drop_column_family` 且在 `Manifest` 提交删除标记后进入 `Dropping` |
| `Dropping` | 拒绝所有新读写请求, 等待持有该列族的旧 `SuperVersion`, `Snapshot` 与 `DBIterator` 全部释放后进入 `Purged` |
| `Purged` | 后台清理其专属物理 `SSTable` 并回收元数据槽位的终态 |

### WriteStall 背压状态

| 状态标识 | 契约含义与状态转移边界 |
| :--- | :--- |
| `Normal` | 四维压力指标均低于软阈值, 前台写入零延迟通过; 任意维度触发软阈值进入 `Delayed`, 触发硬阈值直接进入 `Stopped` |
| `Delayed` | 触发不可变内存表, `L0` slowdown 或待压实字节软上限; 对前台写入施加平滑限速背压 (`no_slowdown` 时直接返回 `Error::Busy`), 压力回落恢复 `Normal`, 触及硬阈值转 `Stopped` |
| `Stopped` | 触发内存配额, `L0` stop 或待压实字节硬上限; 阻塞前台写入等待背压释放后唤醒 (`no_slowdown` 时立即返回 `Error::Busy`) |
