# 专业术语

本文件定义 `AiDb` 核心领域概念与状态机. 所有文档, 代码命名, 注释与对话必须严格使用以下术语, 严禁自行发明同义词.

## 核心概念

| 术语 / 代码标识 | 中文名称 | 严格定义与边界约束 |
| :--- | :--- | :--- |
| `UserKey` | 用户键 | 调用方传入的任意字节切片, 按字典序比较大小, 不含内部序列号与类型后缀 |
| `InternalKey` | 内部键 | 由 `UserKey`, `SequenceNumber` 降序编码与 `ValueType` 组成的引擎内部排序键 |
| `SequenceNumber` | 全局序列号 | 单 `DB` 内单调递增分配的逻辑版本序号 (`< 2^56`), 在全局多 `ColumnFamily` 间共享 |
| `CommittedSequence` | 已提交序列号 | 已完整写入 `WAL` 与 `MemTable` 并对读路径可见的最大 `SequenceNumber` 上界 |
| `ColumnFamily` | 列族 | 单 `DB` 内的逻辑命名空间隔离单元, 独立拥有 `MemTable`, `Version`, `SuperVersion`, 配置与压实回调; `"default"` (`cf_id = 0`) 为内置不可删列族 |
| `ColumnFamilyHandle` | 列族句柄 | 指向存活 `ColumnFamily` 的外部访问句柄, 用于路由读写与生命周期管理 |
| `WriteBatch` | 原子写批 | 调用方构造的跨 `ColumnFamily` 原子操作集合 (`Put`, `Delete`, `DeleteRange`, `Merge`) |
| `WriteGroup` | 并发写组 | `WriteThread` 在单次 Group Commit 周期内聚合的多个并发 `WriteBatch` 执行单元 |
| `WAL` | 预写日志 | 只追加的磁盘顺序日志文件流, 单 `DB` 共享一条流以保障跨列族原子恢复 |
| `LogRecord` | 日志物理分片 | `32 KiB` 分块流中的单个物理帧, 携带 `CRC32C`, 长度与 `Zero`/`Full`/`First`/`Middle`/`Last` 类型 |
| `BatchRecord` | 批级逻辑记录 | 承载单个 `WriteBatch` 或 `WriteGroup` 全部操作的单条完整逻辑 `WAL` 载荷 |
| `MemTable` | 活跃内存表 | 基于并发无锁跳表的当前可写内存缓冲, 仅属于单一 `ColumnFamily` |
| `ImmutableMemTable` | 不可变内存表 | 已达阈值冻结的只读 `MemTable`, 等待后台 Flush 线程落盘为 `L0` `SSTable` |
| `SSTable` | 静态排序表 | 不可变分层磁盘文件, 全部数据块与元块均携带统一先验 `CRC32C` 校验尾 |
| `BlockHandle` | 块句柄 | 描述 `SSTable` 内某个数据块或元块起始偏移与字节长度的定位描述符 |
| `ExternalSst` | 外部静态表 | 由 `SstFileWriter` 离线生成的 `SequenceNumber = 0` 静态表, 经 `ingest_external_file` 零重写挂载并赋予 `global_seqno` |
| `Tombstone` | 点删除墓碑 | 标记单一 `UserKey` 在指定 `SequenceNumber` 被删除的内部记录 |
| `RangeTombstone` | 范围删除墓碑 | 标记半开区间 `[start, end)` 内全部 `UserKey` 在指定 `SequenceNumber` 被逻辑删除的记录 |
| `MergeOperand` | 合并操作数 | 经 `merge` 原语盲写的增量操作载荷, 在读路径或压实期由 `MergeOperator` 折叠 |
| `Version` | 层级版本快照 | 某 `ColumnFamily` 在某一时刻各层存活 `SSTable` 元数据列表的不可变集合 |
| `VersionEdit` | 版本变更记录 | 描述单次原子元数据变更的增量记录 (增删文件, 列族变更, `log_number`, `next_file_number`, `last_sequence`) |
| `VersionSet` | 版本集合管理器 | 维护全部 `ColumnFamily` 当前 `Version` 与活跃 `MANIFEST` 写入状态的元数据协调器 |
| `Manifest` | 元数据日志 | 持久化全部 `VersionEdit` 的日志流, 由 `CURRENT` 原子文件指针定位当前活跃文件 |
| `SuperVersion` | 超级视图 | 某 `ColumnFamily` 经 `arc-swap` 发布的不可变一致读视图, 聚合活跃与不可变 `MemTable`, `Version` 与范围墓碑视图 |
| `Snapshot` | 一致性快照 | 锁定创建时刻 `CommittedSequence` 的只读逻辑时间点, 保护对应版本数据不被压实提前丢弃 |
| `BlockCache` | 分级块缓存 | 实例可注入的分片并发缓存, 划分 High-Pri Pool (索引/过滤器/范围墓碑) 与 Midpoint LRU Data Pool |
| `TableCache` | 文件句柄缓存 | 容量有界的已打开 `SSTable` 文件句柄缓存 |
| `WriteBufferManager` | 写缓冲管理器 | 跨 `ColumnFamily` 或跨 `DB` 统计并限制总 `MemTable` 内存占用的配额管理器 |
| `Compaction` | 后台压实 | 合并多层 `SSTable`, 清理覆盖键/墓碑/过期条目并平衡层间大小的后台任务 |
| `TrivialMove` | 零重写层提升 | 单文件与目标层无键区间重叠且无需语义过滤时, 仅通过更新 `Manifest` 将文件提升至下一层 |
| `Subcompaction` | 并行子压实 | 将大型 `Compaction` 按键边界切分为多个互不重叠的子区间并行执行 |
| `WriteStall` | 写停顿背压 | 当内存表积压, `L0` 文件过多或待压实字节超限时, 对前台写入施加的限速或阻塞流控状态 |
| `Checkpoint` | 目录级快照 | 通过硬链接与文件复制生成的一致性本地数据目录镜像, 可直接作为独立 `DB` 打开 |

## 核心状态与生命周期

### DB 运行生命周期

| 状态标识 | 含义与触发转移条件 |
| :--- | :--- |
| `Unopened` | 初始态; 调用 `DB::open` 或 `DB::open_cf` 并校验配置后进入 `Recovering` |
| `Recovering` | 持有目录独占 `LOCK`, 校验 `CURRENT` 并回放 `Manifest` 与流式重放 `WAL`; 完成后进入 `Running`, 损坏则报错退出 |
| `Running` | 正常响应前台读写与后台 Flush/Compaction 调度; 收到关闭请求转入 `Closing`, 后台遭遇不可恢复错误转入 `BackgroundError` |
| `BackgroundError` | 只读故障降级态; 锁定首个后台错误并拒绝后续全部前台写入, 保留已有数据只读访问直至关闭 |
| `Closing` | 停止接收新写入并触发优雅排空, 通知并等待后台 Flush/Compaction 线程池退出后进入 `Closed` |
| `Closed` | 释放目录独占 `LOCK` 与全部资源句柄的终态 |

### MemTable 生命周期

| 状态标识 | 含义与触发转移条件 |
| :--- | :--- |
| `Active` | 当前 `ColumnFamily` 正在接收前台 `WriteGroup` 写入的唯一可变内存表; 达 `write_buffer_size` 或触发手动 Flush 时冻结为 `Frozen` |
| `Frozen` | 已冻结的 `ImmutableMemTable`, 只读不可写并排队等待后台 Flush 线程调度; 开始写出 `L0` `SSTable` 时进入 `Flushing` |
| `Flushing` | 后台 Flush 线程正在将其内容归并写出为 `L0` `SSTable` 并等待 `Manifest` 提交; 元数据提交成功后进入 `Flushed` |
| `Flushed` | 已持久化至 `L0` 并从新 `SuperVersion` 移除; 当所有持有旧 `SuperVersion` 的在途读句柄释放后进入 `Reclaimed` |
| `Reclaimed` | 内存释放并同步扣减 `WriteBufferManager` 用量的终态 |

### ColumnFamily 生命周期

| 状态标识 | 含义与触发转移条件 |
| :--- | :--- |
| `Active` | 已注册且正常对外提供读写服务的列族; 调用 `drop_column_family` 且在 `Manifest` 提交删除标记后进入 `Dropping` |
| `Dropping` | 拒绝所有新读写请求, 等待持有该列族的旧 `SuperVersion`, `Snapshot` 与 `DBIterator` 全部释放后进入 `Purged` |
| `Purged` | 后台清理其专属物理 `SSTable` 并回收元数据槽位的终态 |

### WriteStall 背压状态

| 状态标识 | 含义与触发转移条件 |
| :--- | :--- |
| `Normal` | 四维压力指标均低于软阈值, 前台写入零延迟通过; 任意维度触发软阈值进入 `Delayed`, 触发硬阈值直接进入 `Stopped` |
| `Delayed` | 触发不可变内存表, `L0` slowdown 或待压实字节软上限; 前台写经平滑令牌桶限速 (`no_slowdown` 时直接返回 `Error::Busy`), 压力回落恢复 `Normal`, 触及硬阈值转 `Stopped` |
| `Stopped` | 触发内存配额, `L0` stop 或待压实字节硬上限; 前台写阻塞于 `Condvar` 等待后台 Flush/Compaction 完成后唤醒 (`no_slowdown` 时立即返回 `Error::Busy`) |
