# compaction: 归并执行, 合并算子与过滤 测试说明

本文件对应 [job-merge-and-filter.md](./job-merge-and-filter.md), 说明多路归并迭代器, 快照安全 `KeyMergeProcessor` 状态机与 `CompactionJob` 端到端故障清理的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/compaction/{merging_iter,processor,output_writer,job}.rs` 底部 `#[cfg(test)] mod tests` 及 `src/compaction/merging_iter_tests.rs`.
- **按需执行命令**:

```sh
cargo test compaction::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `MergingIterator` 多路正反归并` | 构造 `3` 路与超过 `4` 路 (触发二叉堆模式) 的有序流 (含同 `user_key` 多版本), 执行全量正反遍历, `seek` 与 `seek_for_prev` | 输出严格遵循 `compare_internal_key` 序 (`user_key ASC, seq DESC, type ASC`) |
| `[W] `LevelConcatIterator` 跨文件, 缓存与损坏传播` | 构造 `3` 个互不重叠 SST (含外部 `global_seqno` 文件), 挂载 `SstReaderCache` 并注入读取损坏, 另构造共享边界键 SST 序列执行 `seek`/`seek_for_prev` | 无缝跨文件遍历且单文件 `global_seqno` 互不泄漏; 共享边界处精确命中目标 `seq`, 损坏时 `status()` 准确暴露错误 |
| `[W] 快照分段隔离与同段清理` | 同 `user_key` 多版本跨越多个活跃 `Snapshot` 边界 | 每个快照分段各自保留最新可见逻辑版本, 同段更旧版本被清理丢弃 |
| `[W] 最底层 `Delete` 物理丢弃边界` | 分别在最底层与非最底层放置 `seq <= earliest_snapshot` 与 `seq > earliest_snapshot` 的 `Delete` | 仅最底层且 `seq <= earliest_snapshot` 的 `Delete` 物理丢弃, 其余一律保留 |
| `[W] `RangeTombstone` 同段掩盖` | 在同一快照分段与跨快照分段放置 `RangeTombstone` 与旧点键/`Merge` | 仅掩盖同段旧点键并可触发同段 `Merge` 折叠, 跨快照点键不受影响 |
| `[W] `MergeOperator` 折叠传参序与部分合并` | 跨越基底与多层 `Merge` 操作数, 在最底层与非最底层分别触发折叠 | `operands` 按从旧到新 (`seq ASC`) 传参; 非最底层/跨快照段内仅执行 `partial_merge` |
| `[W] 先折叠后过滤与防僵尸墓碑` | 组合 `MergeOperator` 与 `CompactionFilter::filter_with_reader` 返回 `Remove` | 最新可见版本置 `removed_latest_put = true`; 非最底层移除转为同 `seq` `Delete`, 最底层移除物理丢弃 |
| `[W] `CompactionJob` 端到端与 `TrivialMove`` | 分别执行 `TrivialMove`, 常规多 `L0+L1` 压实与多 `SubcompactionRange` 并行压实 | `TrivialMove` 不重写文件; 常规与并行输出互不重叠且同 `user_key` 不跨文件, `removed_latest_puts` 准确 |
| `[W] `FaultFs` 写入失败孤儿文件清理` | 通过 `FaultFs` 在 `CompactionJob` 写入/刷盘阶段注入错误, 并测试空点键下 `RangeTombstone` 裁切 | 任务返回错误且已创建的全部临时输出 SST 被自动删除; 非最底层空点键 `RangeTombstone` 独立保留 |
| `[W] 多 SST 旋转切分同步裁切 `RangeTombstone`` `[Regression]` | 构造跨越多个 `target_file_size_base` 切分输出文件的 `RangeTombstone` 并执行写出 | 产出的多个 SST `smallest_user_key` 严格递增且相邻文件 `largest_user_key <= 下一文件 smallest_user_key`, 裁切后的区间墓碑拼合完整覆盖原区间 |
