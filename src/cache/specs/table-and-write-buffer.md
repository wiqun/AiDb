# cache: 文件句柄缓存与写缓冲配额管理规约

定义锁外打开的 `TableCache` 与全无锁原子双水位的 `WriteBufferManager`. 对应测试见 [table-and-write-buffer-test.md](./table-and-write-buffer-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Req["get_or_open(key, fs, path)"] --> Lookup["短暂持分片锁查找 LruArena"]
    Lookup -->|命中| Hit["移动至表头并返回 Arc dyn RandomAccessFile"]
    Lookup -->|未命中| Open["释放锁后调用 fs.open_random_access"]
    Open -->|成功| Insert["重新持锁插入并按配额驱逐最旧 FD"]
    Open -->|失败| Err["透传 Error 不污染缓存"]
```

- **严禁持锁磁盘 I/O**: `TableCache::get_or_open` 在未命中时必须先释放分片锁再调用 `fs.open_random_access(path)`, 避免慢磁盘打开阻塞同一分片下的其它并发命中请求.
- **单向 DAG 边界**: `TableCache` 仅存储 `Arc<dyn RandomAccessFile>`, 不反向依赖 `sstable::SSTableReader`.
- **双水位写缓冲记账**: `WriteBufferManager` 通过 `AtomicUsize` 追踪全局 `memory_usage` (含活跃与冻结待刷盘内存表) 与 `mutable_memtable_usage` (仅活跃可变内存表), 分离「触发主动 Flush」与「触发写停顿背压」两级信号.

## 2. 数据结构与状态定义

### `TableCache` 关键类型

| 类型 / 常量 | 说明与约束 |
| :--- | :--- |
| `TableCacheKey` | `{ pub namespace_id: u64, pub file_number: u64 }`, 支持多实例隔离共享 |
| 分片数 | 固定 `16` 分片 (`FxHasher` 散列 `TableCacheKey`), 按 `max_open_files` 均分容量 |
| `capacity == 0` | 禁用缓存, `get_or_open` 每次直接调用 `fs.open_random_access(path)` |

### `WriteBufferManager` 水位模型

| 水位 / 字段 | 计算与触发条件 |
| :--- | :--- |
| `buffer_size` | 全局总内存硬上限 (`0` 表示禁用配额限制) |
| `mutable_limit` | 主动刷盘软水位 (默认 `buffer_size * 7 / 8`) |
| `should_flush()` | `enabled() && (mutable_memtable_usage >= mutable_limit \|\| memory_usage >= buffer_size)` |
| `should_stall()` | `enabled() && allow_stall && memory_usage >= buffer_size` |

## 3. 接口定义与行为约定

```rust
impl TableCache {
    pub fn new(max_open_files: usize) -> Self;
    pub fn new_namespace_id(&self) -> u64;
    pub fn get_or_open(
        &self,
        key: TableCacheKey,
        fs: &dyn FileSystem,
        path: &Path,
    ) -> Result<Arc<dyn RandomAccessFile>>;
    pub fn evict(&self, key: &TableCacheKey) -> bool;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn capacity(&self) -> usize;
    pub fn stats(&self) -> CacheStats;
}

impl WriteBufferManager {
    pub fn new(buffer_size: usize, allow_stall: bool) -> Self;
    pub fn enabled(&self) -> bool;
    pub fn buffer_size(&self) -> usize;
    pub fn mutable_limit(&self) -> usize;
    pub fn memory_usage(&self) -> usize;
    pub fn mutable_memtable_usage(&self) -> usize;
    pub fn reserve_mem(&self, bytes: usize);
    pub fn schedule_free_mem(&self, bytes: usize);
    pub fn free_mem(&self, bytes: usize);
    pub fn should_flush(&self) -> bool;
    pub fn should_stall(&self) -> bool;
}
```

- **`WriteBufferManager` 三阶段记账**: 新写分配调用 `reserve_mem` 同时增加 `memory_usage` 与 `mutable_memtable_usage`; 冻结 `MemTable` 调用 `schedule_free_mem` 仅饱和扣减 `mutable_memtable_usage`; Flush 完毕回收内存表调用 `free_mem` 饱和扣减 `memory_usage`, 严禁整数下溢.
