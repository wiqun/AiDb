# sstable: 读取与双向迭代器 测试说明

本文件对应 [reader-and-iterator.md](./reader-and-iterator.md), 说明多版本点查, Bloom 过滤, `RangeTombstone` 覆盖, `SstReaderCache` / `BlockCache` 协同, `global_seqno` 映射及顺序预读的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/sstable/{reader,reader_cache,iterator}.rs` 底部 `#[cfg(test)] mod tests`, `src/sstable/reader_tests.rs` 与公共测试包装 `src/common/test_util.rs`.
- **按需执行命令**:

```sh
cargo test sstable::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 多版本点查六态语义` | 同 `user_key` 依次写入 `Put@10`, `Delete@20`, `Merge@30`, `Put@40`, 按不同 `read_seq` 点查 | `5 -> NotFound`, `10 -> Found`, `20 -> Deleted`, `30 -> Merge`, `40 -> Found` |
| `[W] `RangeTombstone` 覆盖语义` | 写入点键 `("k", 10)`, `("k", 30)` 与覆盖 `["a", "z")@20` 的 `RangeTombstone` | `read_seq = 15 -> Found`, `25 -> Deleted`, `35 -> Found` |
| `[W] Bloom 过滤拦截缺失键` | 插入 `500` 个键并开启 `Statistics`, 查询 `200` 个不存在的键 | `stats.bloom_useful` 显著大于 `0`, 跳过 `IndexBlock` 与 `DataBlock` 读取 |
| `[W] `BlockCache` 填充与 `High-Pri` Pin 保护` | 挂载 `BlockCache` 与 `TableCache`, 分别以 `fill_cache = true/false` 读取 | `fill_cache = true` 命中率提升且 `Index`/`Filter` 保持常驻; `false` 不写入 `DataBlock` |
| `[W] 外部 SST `global_seqno` 透明映射` | 打开 `SstFileWriter` 生成的 `seq = 0` SST 并指定 `global_seqno = Some(777)` | 点查 `500 -> NotFound`, `777 -> Found`; 迭代器返回条目的序列号均为 `777` |
| `[W] `SstReaderCache` 命中, 驱逐与容量淘汰` | 重复打开同一文件号, 调用 `evict`, 以及写入超过 `max_open_files` 的文件集合 | 命中复用同一 `Arc<SSTableReader>`; `evict` 精确移除; 超限触发有界淘汰 |
| `[W] 双向 `SSTableIterator` 跨块遍历` | 构造至少跨 `5` 个 `DataBlock` 的数据集执行全量正反扫描与随机 `seek`/`seek_for_prev` | 所有遍历方向与定位结果与预期有序序列 100% 一致 |
| `[W] 顺序预读与 `FaultFs` 损坏回退` | 大文件前向顺序扫描触发预读, 并在块读取或后半段注入 `FaultFs` 错误/损坏 | 正常段完整产出, 损坏块准确暴露 `Error::Corruption` 且 `status()` 返回非 `Ok` |
| `[W] `SSTableReader` 批量点查多块 `Merge` 链跨轮收集` | 小 `block_size` 构造跨多块 `Merge` 链 SST, 循环调用 `get_batched` 并在 `NeedsRead` 后 `execute_pending` | 至少两轮后返回与同步 `get` 完全一致的 `MergeWithBase` 操作数顺序 |
| `[W] 顺序迭代批量 `read_multi_at` 预读` | `RecordingFs` 包装 `PosixFs` 打开多块 `SSTable`, 前向顺序扫描全部条目 | `ra_batch_calls > 0` 且单次批量跨多个块 `ReadSpan` (`ra_batch_max_spans >= 2`), 扫描结果完整 |
| `[W] `BlockIterator` 懒重启点与二次查找语义` `[Regression]` | 连续前向 `next()` 与同块回溯 `seek` / `seek_for_prev` | 懒更新 `restart_index` 在任意正向/反向重定位后与基线二分结果完全一致 |
