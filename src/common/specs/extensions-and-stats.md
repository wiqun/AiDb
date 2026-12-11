# common: 扩展回调, 内部迭代器与原子指标规约

定义引擎扩展回调 Trait (`MergeOperator`, `CompactionFilter`, `CompactionPointReader`, `CompactionRemovalListener`), 内部统一迭代器 `InternalIterator` 以及零外部依赖的无锁原子 `Statistics` 体系. 对应测试见 [extensions-and-stats-test.md](./extensions-and-stats-test.md).

## 1. 核心机制

```mermaid
sequenceDiagram
    participant Job as CompactionJob
    participant Merge as MergeOperator
    participant Filter as CompactionFilter
    participant DB as DB安装SuperVersion
    participant Listener as CompactionRemovalListener
    Job->>Merge: 按Snapshot边界分段折叠
    Merge-->>Job: Put(value) 或 Delete
    Job->>Filter: filter_with_reader(level, user_key, value, reader)
    Filter-->>Job: Keep 或 Remove
    Job-->>DB: 返回新SST与removed_latest_puts
    DB->>DB: Manifest提交并原子发布SuperVersion
    DB->>Listener: on_latest_put_removed(cf_id, user_key)
```

- **执行时序不变量**: 归并热路径先执行 `MergeOperator` 折叠, 仅对产出的最终 `Put` 调用 `CompactionFilter::filter_with_reader`; `CompactionRemovalListener` 严格延后至 `SuperVersion` 原子切换之后在 `db` 层触发, 确保监听器内点查看到最新视图.
- **实例级指标隔离**: `Statistics` 按 `DB` 实例创建或注入, 全热路径采用分片无锁原子计数 (`op_counts`) 与 `1/64` 采样门控 (`(count & 63) == 0`) 采集 `op_durations` 直方图, 不引入 OTel 或 Prometheus SDK 依赖.

## 2. 扩展接口定义

### `InternalIterator`

```rust
pub trait InternalIterator {
    fn valid(&self) -> bool;
    fn seek_to_first(&mut self);
    fn seek_to_last(&mut self);
    fn seek(&mut self, target: &[u8]);
    fn seek_for_prev(&mut self, target: &[u8]);
    fn next(&mut self);
    fn prev(&mut self);
    fn key(&self) -> &[u8];
    fn value(&self) -> &[u8];
    fn status(&self) -> Result<()>;
}
```

- **生命周期与错误传递**: 调用方读取 `key()`/`value()` 前必须检查 `valid() == true`; 当底层出现块损坏或 I/O 错误时, 迭代器将 `valid()` 置为 `false` 并通过 `status()` 返回具体 `Error`.

### `MergeOperator` 与 `CompactionFilter`

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutput {
    Put(Vec<u8>),
    Delete,
}

pub trait MergeOperator: Send + Sync {
    fn name(&self) -> &str;
    fn full_merge(
        &self,
        user_key: &[u8],
        existing_value: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput>;

    fn partial_merge(&self, _user_key: &[u8], _operands: &[&[u8]]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterDecision {
    Keep,
    Remove,
}

pub trait CompactionPointReader: Send + Sync {
    fn get(&self, user_key: &[u8]) -> Result<Option<Vec<u8>>>;

    fn get_cf(&self, _cf_id: u32, _user_key: &[u8]) -> Result<Option<Vec<u8>>> {
        Err(crate::common::error::Error::InvalidArgument(
            "CompactionPointReader::get_cf is not supported by this reader".into(),
        ))
    }
}

pub trait CompactionFilter: Send + Sync {
    fn filter(&self, level: usize, user_key: &[u8], value: &[u8]) -> FilterDecision;

    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        _reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        self.filter(level, user_key, value)
    }
}

pub trait CompactionRemovalListener: Send + Sync {
    fn on_latest_put_removed(&self, cf_id: u32, user_key: &[u8]);
}
```

- **`MergeOperator` 顺序约定**: `operands` 切片按写入时间**从旧到新** (`SequenceNumber` 升序) 排列; 若 `full_merge` 或 `partial_merge` 返回 `Err`, 读或压实操作必须中止并返回错误, 严禁丢弃操作数.
- **`CompactionFilter` 安全约定**: `user_key` 为剥离了 8B 内部编码后缀的纯净用户键; 实现者严禁在 `filter`/`filter_with_reader` 内写入引擎或 `panic!`.
- **`CompactionRemovalListener` 去重约定**: 单次 `CompactionJob` 内对同一 `user_key` 至多触发一次 `on_latest_put_removed(cf_id, user_key)`.

## 3. 无锁原子 `Statistics` 分组定义

| 指标分组 | 枚举 / 核心字段 | 说明 |
| :--- | :--- | :--- |
| **操作计数与延迟** | `DbOp` (`Get`, `MultiGet`, `KeyExists`, `Put`, `Delete`, `DeleteRange`, `Merge`, `WriteBatch`, `Snapshot`, `Iter`), `op_counts`, `op_durations` (`AtomicHistogram`) | 覆盖全公开读写原语吞吐与微秒延迟分布 |
| **缓存与过滤器** | `block_cache_high_pri_hits`, `block_cache_high_pri_misses`, `block_cache_data_hits`, `block_cache_data_misses`, `block_cache_evictions`, `bloom_useful`, `bloom_false_positive` | 量化两级缓存命中率与 Bloom 过滤收益 |
| **写放大与压实** | `logical_write_bytes`, `wal_written_bytes`, `flush_written_bytes`, `compaction_read_bytes`, `compaction_written_bytes`, `tombstone_compactions`, `periodic_compactions`, `trivial_moves`, `flush_count`, `compaction_count` | 观测写放大系数, Flush/压实完成次数与墓碑/周期压实触发频次 |
| **背压与停顿** | `WriteStallKind` (`MemTable`, `L0Files`, `PendingCompactionBytes`, `WriteBufferManager`), `write_stall_counts`, `write_stall_durations`, `write_stall_delayed_bytes`, `write_stall_no_slowdown_rejects` | 精确归因四维写停顿耗时与非阻塞拒绝次数 |
| **恢复观测** | `recovery_wal_replay_duration_us`, `recovery_wal_replayed_bytes`, `recovery_manifest_duration_us` | 记录 `DB::open` 启动恢复耗时与重放字节 |

```rust
impl Statistics {
    pub fn new() -> Self;
    pub fn snapshot(&self) -> StatsSnapshot;
}

impl AtomicHistogram {
    pub fn record(&self, value_us: u64);
    pub fn percentile(&self, p: f64) -> u64;
}
```
