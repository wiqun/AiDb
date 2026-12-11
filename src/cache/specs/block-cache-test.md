# cache: 分级防扫描污染块缓存 测试说明

本文件对应 [block-cache.md](./block-cache.md), 说明 `BlockCache` 的组件白盒测试与并发验证场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/cache/lru_arena.rs` 与 `src/cache/block_cache_tests.rs`.
- **按需执行命令**:

```sh
cargo test cache::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 配置校验与禁用模式` | 构造 `num_shards` 非 2 的幂, `high_pri_pool_ratio >= 1.0`, `hot_data_ratio > 1.0`; 以及 `capacity = 0` 模式 | 非法配置返回 `Err(Error::InvalidArgument(_))`; `capacity = 0` 插入不缓存, `insert_pinned` 正常返回可读载荷 |
| `[W] 多命名空间隔离与覆盖更新` | 分配两个 `namespace_id`, 使用相同 `(file_number, block_offset)` 插入不同载荷并执行覆盖与 `erase` | 两命名空间互不冲突; 覆盖后读取新值且总 `usage_bytes` 精确更新 |
| `[W] 抗扫描污染与热块晋升` | 预热 `High` 索引块与二次命中的 `hot_data` 块, 随后连续写入 `10x` 容量的一次性 `Data` 扫描块 | 一次性扫描块在 `cold_data` 快速淘汰; `high_pri` 与已晋升 `hot_data` 块保持高留存不被冲刷 |
| `[W] `PinGuard` 防驱逐与 Drop 补驱逐` | 通过 `insert_pinned`/`get_pinned` 钉住高优块并写入超容量数据, 随后 `Drop` `PinGuard` | 持有期间 pinned 块不被驱逐; `Drop` 后可被正常驱逐且 `usage_bytes` 回落至预算内 |
| `[W] 单块超分片上限保护` | 插入大于单分片容量 `shard_cap` 的超大 `Data` 块, 以及多 `num_shards` 下位于高优总预算内的 `High` 块 | 超限 `Data` 块跳过入缓存且不清空分片内已有热数据; 处于高优总预算内的 `High` 块正常准入并命中 |
| `[W] `Statistics` 精准统计` | 注入 `Arc<Statistics>` 执行 `High` 与 `Data` 混合命中/未命中/驱逐 | `block_cache_high_pri_*`, `block_cache_data_*` 与 `block_cache_evictions` 与操作精确吻合 |
| `[W] 多线程并发读写与 Pin 压测` | `8` 线程并发执行 `get`, `get_pinned`, `insert`, `erase` 与 `Drop` `PinGuard` | 无死锁, 无数据错乱, 结束后 `usage_bytes <= capacity` 且全部 `pin_count` 归零 |
| `[W] `with_parsed` 零容量统计与 `HitParsed` 只读读取` `[Regression]` | `capacity = 0` 下调用 `with_parsed`; 以及 `insert_parsed` 后在 `hot_data` 连续触发 `with_parsed` 与 `get` | 零容量准确累计 `lookups`/`misses`; 已解析热块在不升级写锁的前提下完整返回原始字节 |
