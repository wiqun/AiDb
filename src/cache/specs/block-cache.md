# cache: 分级防扫描污染块缓存规约

定义 `BlockCache` 的分片并发架构, 三段真实 O(1) LRU 准入与驱逐策略, `PinGuard` 生命周期以及与 `Statistics` 的联动契约. 对应测试见 [block-cache-test.md](./block-cache-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Insert["insert / get"] --> Route["哈希路由至配置分片"]
    Route -->|High| HP["high_pri 链表 (默认 25%)"]
    Route -->|Data 新插入| Cold["cold_data 链表 (Midpoint)"]
    Cold -->|二次命中| Hot["hot_data 链表 (默认 50%)"]
    Hot -->|超预算降级| Cold
    Evict["超 shard_cap 驱逐"] -->|"1. 优先驱逐"| Cold
    Evict -->|"2. 其次驱逐"| Hot
    Evict -->|"3. 兜底驱逐"| HP
```

- **实例级命名空间隔离**: `BlockCache::new_namespace_id(&self) -> u64` 基于实例内 `AtomicU64` 递增分配, 零全局静态变量; 多 `DB` 或多 `ColumnFamily` 通过不同的 `namespace_id` 在同一 `BlockCache` 内安全隔离共享配额.
- **三段并发分片与读写分离**: 每个分片通过共享读/独占写隔离维护 `high_pri`, `cold_data`, `hot_data` 三条索引式双向链表与分片内统计计数; 分片读写状态结构与统计计数结构分别 64B 对齐, 避免读写状态所在缓存行被统计原子更新污染; `hot_data` 与 `high_pri` 命中走只读共享快路径, 仅原子标记 `accessed` 位而无需链表变更; `cold_data` 命中升级独占写并晋升至 `hot_data` 表头.
- **防扫描污染策略**:
  - `BlockPriority::High` (Index / Filter / RangeTombstone 块) 准入 `high_pri` 链表, 命中通过 `accessed` 位保留热度;
  - `BlockPriority::Data` 新插入块落入 `cold_data` 表头; 仅当 `cold_data` 中的块被**再次命中**时晋升至 `hot_data` 表头 (`hot_data` 超出 `hot_budget` 时按 Second-Chance 时钟扫描表尾降级回 `cold_data` 表头); 一次性范围扫描或大块读取在冷段末尾被快速淘汰, 不污染热块与索引块.
- **Second-Chance 驱逐与 `PinGuard` 保护**: 分片总字节超出 `shard_cap` 时按 `cold_data 表尾 -> hot_data 表尾 -> high_pri 表尾` 顺序跳过 `pin_count > 0` 节点, 并对 `accessed == true` 的节点给予一次清零重放机会后执行 O(1) 驱逐; `PinGuard` 在 `Drop` 时递减 `pin_count` 并按需触发补驱逐.
- **单块超限保护**: 当 `capacity == 0` 时跳过入缓存 (其中 `with_parsed` 等读路径仍完整记录 `lookups`/`misses` 统计); 普通块 (`BlockPriority::Data`) 单块上限为 `shard_cap`, 高优元数据块 (`BlockPriority::High`, 如大文件 `IndexBlock`/`Filter`) 单块准入上限放宽至 `max(shard_cap, round(capacity * high_pri_pool_ratio))`, 避免多分片下大型元数据块被误拒导致反复重解码; 超限块跳过入缓存 (不清空热数据), `insert_pinned` 仍返回持有该 `Bytes` 的 `PinGuard`.

## 2. 数据结构与字段定义

| 类型 / 字段 | 说明与约束 |
| :--- | :--- |
| `CacheKey` | `{ namespace_id: u64, file_number: u64, block_offset: u64 }` |
| `BlockPriority` | `High` (索引/过滤器/范围墓碑块), `Data` (普通数据块) |
| `BlockCacheConfig` | `capacity: usize`, `num_shards: usize` (须为 2 的幂, 默认 `64`), `high_pri_pool_ratio: f64` (`[0.0, 1.0)`, 默认 `0.25`), `hot_data_ratio: f64` (`[0.0, 1.0]`, 默认 `0.50`) |
| `CacheStats` | `{ lookups: u64, hits: u64, misses: u64, insertions: u64, evictions: u64 }` 及 `hit_rate(&self) -> f64` |
| `PinGuard` | 持有 `(Arc<BlockCache>, CacheKey, Bytes)`, 实现 `Deref<Target = [u8]>`, 生命周期 `'static` |

## 3. 接口定义与行为约定

```rust
impl BlockCacheConfig {
    pub fn with_capacity(capacity: usize) -> Self;
    pub fn validate(&self) -> Result<()>;
}

impl BlockCache {
    pub fn new(config: BlockCacheConfig, stats: Option<Arc<Statistics>>) -> Result<Arc<Self>>;
    pub fn with_capacity(capacity: usize, stats: Option<Arc<Statistics>>) -> Arc<Self>;
    pub fn new_namespace_id(&self) -> u64;
    pub fn get(&self, key: &CacheKey, priority: BlockPriority) -> Option<Bytes>;
    pub fn get_parsed<T: Any + Send + Sync>(&self, key: &CacheKey, priority: BlockPriority) -> Option<Arc<T>>;
    pub fn with_parsed<T: Any + Send + Sync, R>(&self, key: &CacheKey, priority: BlockPriority, f: impl FnOnce(&T) -> R) -> Option<R>;
    pub fn get_pinned(self: &Arc<Self>, key: &CacheKey, priority: BlockPriority) -> Option<PinGuard>;
    pub fn insert(&self, key: CacheKey, value: Bytes, priority: BlockPriority);
    pub fn insert_parsed<T: Any + Send + Sync>(&self, key: CacheKey, value: Bytes, parsed: Arc<T>, priority: BlockPriority);
    pub fn insert_pinned(self: &Arc<Self>, key: CacheKey, value: Bytes, priority: BlockPriority) -> PinGuard;
    pub fn erase(&self, key: &CacheKey) -> bool;
    pub fn stats(&self) -> CacheStats;
}
```

- **`Statistics` 联动**: 命中/未命中按 `priority` 分别累加 `block_cache_high_pri_hits/misses` 或 `block_cache_data_hits/misses`, 驱逐累加 `block_cache_evictions`. 调用方将外部 `BlockCache` 注入 `DB` 时, 须将同一个 `Arc<Statistics>` 同时传入 `BlockCache` 与 `DbOptions.statistics`, 否则 `DB::statistics()` 中全部 `block_cache_*` 指标保持为 `0`.
- **解析对象复用与只读借用**: `insert_parsed` / `get_parsed` / `with_parsed` 支持将解码后 `Block` 或过滤块挂接在缓存条目上; `with_parsed` 在读锁保护下零 `Arc` 克隆借用访问, `get` 命中已挂接解析对象的 `hot_data`/`high_pri` 条目时走只读窥探路径避免不必要地升级写锁.
- **覆盖更新语义**: 对已存在 `key` 重新 `insert` 时保留其原有 `pin_count` 并更新长度与链表位置.
