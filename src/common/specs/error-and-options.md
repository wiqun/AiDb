# common: 错误类型与配置规约

定义 `AiDb` 全仓统一的类型化错误 `Error` 与纯同步嵌入式配置体系 (`DbOptions`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions`). 对应测试见 [error-and-options-test.md](./error-and-options-test.md).

## 1. 核心流程与边界

```mermaid
flowchart LR
    Caller["调用方"] --> Opts["DbOptions / ColumnFamilyOptions"]
    Opts --> Validate["validate 参数边界校验"]
    Validate -->|合法| Ok["返回 Ok(()) 注入引擎"]
    Validate -->|越界或冲突| Err["返回 Error::InvalidArgument"]
```

- **DAG 解耦边界**: `common` 不依赖 `cache`, 因此 `DbOptions` 与 `ColumnFamilyOptions` 仅承载纯配置参数及 `common` 内抽象 (`Arc<dyn FileSystem>`, `Arc<Statistics>`, `Arc<dyn MergeOperator>`, `Arc<dyn CompactionFilter>`, `Arc<dyn CompactionRemovalListener>`); 运行时资源句柄 (`BlockCache`, `TableCache`, `WriteBufferManager`, 共享线程池) 由上层 `db` 通过资源容器或 `ColumnFamilyDescriptor` 注入.
- **零 Panic 错误模型**: 严禁静默吞错或触发 `panic!`, 底层系统失败, 格式损坏, 超限背压与配置冲突均通过 `Error` 显式向上返回.

## 2. 数据结构与字段定义

### 错误枚举与结果别名

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    Io(std::io::Error),
    Corruption(String),
    Busy(String),
    NotFound,
    InvalidArgument(String),
    InvalidState(String),
    ColumnFamilyDropped(u32),
    BackgroundError(String),
}

pub type Result<T> = std::result::Result<T, Error>;
```

- `Error::Io`: 透传 `std::io::Error`, 实现 `From<std::io::Error>`.
- `Error::Corruption`: `WAL`, `Manifest`, `SSTable` 魔数, 长度越界, CRC32C 校验失败或 `CURRENT` 缺失/损坏.
- `Error::Busy`: 目录独占 `LOCK` 已被占用或启用 `WriteOptions::no_slowdown` 时遭遇 `WriteStall`.
- `Error::ColumnFamilyDropped(u32)`: 访问已删除或正在清理的 `ColumnFamily` (`cf_id`).
- `Error::BackgroundError`: 后台 Flush/Compaction 遭遇不可恢复错误后锁定并返回给后续前台写入.

### 压缩类型

```rust
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum CompressionType {
    #[default]
    None = 0,
    Lz4 = 1,
    Snappy = 2,
    Zstd = 3, // 需启用 Cargo `zstd` feature
}
```

### `DbOptions` 配置字段

| 字段 | 类型 | 默认值 | 说明与合法边界 |
| :--- | :--- | :--- | :--- |
| `create_if_missing` | `bool` | `true` | 目录不存在时自动创建 |
| `error_if_exists` | `bool` | `false` | 目录已存在时报错 |
| `max_open_files` | `usize` | `1000` | 单实例默认 `TableCache` 句柄上限, 必须 `>= 16` |
| `use_wal` | `bool` | `true` | 是否启用 `WAL` 持久化 |
| `max_wal_size` | `u64` | `64 MiB` | 单 `WAL` 文件轮转阈值, `0` 表示禁用单文件大小轮转 |
| `max_total_wal_size` | `u64` | `512 MiB` | 未回收 `WAL` 总上限, 超限触发冷 CF 自动 Flush (`0` 表示按 `write_buffer_size` 倍数推导) |
| `wal_preallocate_size` | `u64` | `0` | 活跃 WAL 预分配并零填充字节数 (`0` 禁用); 非 0 时必须 `<= max_wal_size` |
| `group_commit_batch_us` | `u64` | `0` | Group Commit Leader 额外聚合等待微秒数 |
| `max_manifest_size` | `usize` | `64 MiB` | `MANIFEST` 轮转阈值, 必须 `>= 64 KiB` |
| `max_background_flushes` | `usize` | `2` | 默认独立 Flush 线程数, 必须 `>= 1` |
| `max_background_compactions` | `usize` | `4` | 默认独立 Compaction 线程数, 必须 `>= 1` |
| `delayed_write_rate_bytes_per_sec` | `u64` | `16 MiB` | `WriteStall` `Delay` 阶段令牌桶基准速率, 必须 `> 0` |
| `fs` | `Option<Arc<dyn FileSystem>>` | `None` | 为 `None` 时默认构造 `PosixFs` |
| `statistics` | `Option<Arc<Statistics>>` | `None` | 为 `None` 时按实例自动创建 |

### `ColumnFamilyOptions` 配置字段

| 字段 | 类型 | 默认值 | 说明与合法边界 |
| :--- | :--- | :--- | :--- |
| `write_buffer_size` | `usize` | `64 MiB` | 单 `MemTable` 冻结字节阈值, 必须 `>= 64 KiB` |
| `max_write_buffer_number` | `usize` | `4` | 单 CF 最大 `MemTable` 总数, 必须 `>= 2` |
| `min_write_buffer_number_to_merge` | `usize` | `1` | 触发 Flush 前合并内存表数, 须满足 `1 <= min <= max_write_buffer_number` |
| `block_size` | `usize` | `4 KiB` | `SSTable` Data Block 目标大小, 必须 `>= 256` |
| `block_restart_interval` | `usize` | `16` | 前缀压缩重启点间隔, 必须 `>= 1` |
| `enable_block_hash_index` | `bool` | `true` | 是否在 Data Block 尾部附加紧凑 Hash Index |
| `compression` | `CompressionType` | `Lz4` | 默认块压缩算法; 未开启 `zstd` feature 时指定 `Zstd` 报错 |
| `compression_per_level` | `Vec<CompressionType>` | `[]` | 按层覆盖压缩算法; 长度超过 `max_levels` 报错 |
| `bloom_false_positive_rate` | `f64` | `0.01` | Bloom Filter 假阳性率 (`0.0` 禁用, 启用时须在 `(0.0, 1.0)` 内) |
| `memtable_bloom_ratio` | `f64` | `0.0` | `MemTable` Whole-Key Bloom 位图占 `write_buffer_size` 的字节比例 (`0.0` 禁用, 启用时须在 `(0.0, 0.25]` 内); 位图内存计入 `MemTable` 近似字节与 `WriteBufferManager` |
| `max_levels` | `usize` | `7` | LSM 最大层级数, 必须 `>= 2` |
| `level0_compaction_trigger` | `usize` | `4` | L0 触发 Compaction 文件数, 必须 `>= 1` |
| `level0_slowdown_writes_trigger` | `usize` | `8` | L0 写减速阈值, 必须 `>= level0_compaction_trigger` |
| `level0_stop_writes_trigger` | `usize` | `16` | L0 写停止阈值, 必须 `>= level0_slowdown_writes_trigger` |
| `max_bytes_for_level_base` | `u64` | `256 MiB` | L1 基准目标字节数 (同时作 L0 字节触发阈值), 必须 `> 0` |
| `max_bytes_for_level_multiplier` | `u64` | `10` | 相邻层容量倍率, 必须 `>= 2` |
| `target_file_size_base` | `u64` | `64 MiB` | Compaction 输出单文件目标字节, 必须 `> 0` |
| `max_compaction_bytes` | `u64` | `1600 MiB` | 单次 Compaction 祖父层最大重叠字节, 必须 `>= target_file_size_base` |
| `level_compaction_dynamic_level_bytes` | `bool` | `true` | 是否启用动态层目标容量 |
| `subcompaction_min_size` | `u64` | `64 MiB` | 触发 Subcompaction 的输入字节下限 (`0` 表示禁用) |
| `max_subcompactions` | `usize` | `4` | 单任务最大并行 Subcompaction 数, 必须 `>= 1` |
| `tombstone_compaction_ratio` | `f64` | `0.25` | 触发墓碑密度压实的阈值, 须在 `(0.0, 1.0]` 内 |
| `periodic_compaction_secs` | `u64` | `0` | 周期性压实文件年龄阈值秒数 (`0` 表示禁用) |
| `soft_pending_compaction_bytes_limit` | `u64` | `64 GiB` | 待压实字节减速软上限, 必须 `> 0` |
| `hard_pending_compaction_bytes_limit` | `u64` | `256 GiB` | 待压实字节停顿硬上限, 必须 `>= soft_pending_compaction_bytes_limit` |
| `merge_operator` | `Option<Arc<dyn MergeOperator>>` | `None` | 列族专属 `MergeOperator` |
| `compaction_filter` | `Option<Arc<dyn CompactionFilter>>` | `None` | 列族专属 `CompactionFilter` |
| `compaction_removal_listener` | `Option<Arc<dyn CompactionRemovalListener>>` | `None` | 列族专属最新 `Put` 丢弃监听器 |

### 读写选项 (`ReadOptions` 与 `WriteOptions`)

| 类型 | 字段 | 类型 | 默认值 | 行为约束 |
| :--- | :--- | :--- | :--- | :--- |
| `ReadOptions` | `fill_cache` | `bool` | `true` | `false` 时绕过 `BlockCache` 插入, 防止扫描污染 |
| `ReadOptions` | `verify_checksums` | `bool` | `true` | 保持开启块级 `CRC32C` 校验 (严禁环境变量全局绕过) |
| `ReadOptions` | `iterate_lower_bound` | `Option<Bytes>` | `None` | 迭代下界 (含) |
| `ReadOptions` | `iterate_upper_bound` | `Option<Bytes>` | `None` | 迭代上界 (不含) |
| `WriteOptions` | `sync` | `bool` | `false` | `true` 时等待本批 `WAL` 完成 `fsync` 落盘后返回 |
| `WriteOptions` | `disable_wal` | `bool` | `false` | `true` 时跳过 `WAL` 写入 (不提供崩溃持久保证) |
| `WriteOptions` | `no_slowdown` | `bool` | `false` | `true` 时遭遇 `WriteStall` 立即返回 `Error::Busy` |

## 3. 接口定义与行为约定

```rust
impl DbOptions {
    pub fn for_testing() -> Self;
    pub fn validate(&self) -> Result<()>;
}

impl ColumnFamilyOptions {
    pub fn for_testing() -> Self;
    pub fn validate(&self) -> Result<()>;
}
```

- **默认与测试预设**: `DbOptions::default()` 与 `ColumnFamilyOptions::default()` 面向生产均衡负载; `for_testing()` 提供小容量 (`write_buffer_size = 1 MiB`, `block_size = 512`, `bloom_false_positive_rate = 0.0`, `compression = CompressionType::None`) 以加速单元测试.
- **序列化兼容**: 纯标量配置字段支持 `serde::{Serialize, Deserialize}` 并标记 `#[serde(default)]`, 非序列化句柄字段 (`fs`, `statistics`, 回调 Trait) 使用 `#[serde(skip)]`.
