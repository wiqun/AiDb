# cache: 文件句柄缓存与写缓冲配额管理 测试说明

本文件对应 [table-and-write-buffer.md](./table-and-write-buffer.md), 说明 `TableCache` 与 `WriteBufferManager` 的单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/cache/table_cache.rs` 与 `src/cache/write_buffer_manager.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test cache::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] `TableCache` 命中复用与超限驱逐** | 设置小容量 `TableCache` 连续打开超过上限数量的文件并重复访问热点文件 | 命中时复用同一 `Arc` 句柄且 `hits` 递增; 超限后驱逐最旧句柄并保留热点 |
| **[单元测试] `TableCache` `evict` 与跨命名空间隔离** | 两个 `namespace_id` 使用同一 `file_number` 插入后对其中一个执行 `evict` | 被 `evict` 的键失效并释放槽位, 另一命名空间句柄不受影响 |
| **[单元测试] `TableCache` 锁外错误透传与零容量模式** | 使用 `PosixFs` 打开不存在文件, 以及 `max_open_files = 0` 透传模式 | 不存在文件透传 `Err(Error::Io(_))` 且不计入缓存; 零容量模式 `len() == 0` |
| **[组件测试] `TableCache` 多线程并发打开** | `8` 线程并发对同一批文件调用 `get_or_open` | 全部成功返回正确文件长度, `len() <= capacity()` |
| **[单元测试] `WriteBufferManager` 三阶段记账与水位** | 依次调用 `reserve_mem`, `schedule_free_mem`, `free_mem` 跨过 `mutable_limit` 与 `buffer_size` | `should_flush` 与 `should_stall` 状态精确切换; 超额 `free_mem` 饱和归零不下溢 |
| **[单元测试] `WriteBufferManager` 并发记账守恒** | `8` 线程并发对称执行 `reserve_mem` -> `schedule_free_mem` -> `free_mem` | 全部线程完成后 `memory_usage == 0` 且 `mutable_memtable_usage == 0` |
