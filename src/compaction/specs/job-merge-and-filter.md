# compaction: 归并执行, 合并算子与过滤规约

定义 `LevelConcatIterator` / `MergingIterator` 多路归并, `KeyMergeProcessor` 快照安全状态机与 `CompactionJob` 并行落盘及故障清理契约. 对应测试见 [job-merge-and-filter-test.md](./job-merge-and-filter-test.md).

## 1. 多路归并迭代器

- `LevelConcatIterator`: 面向已按 `smallest_user_key` 升序且互不重叠的 `L1+` 文件切片, 支持通过 `LevelConcatIterator::with_reader_cache` 复用实例级 `SstReaderCache` 延迟打开当前光标所在的 `SSTableReader`, 复用健康同文件游标并按单文件精确隔离 `global_seqno` (`(meta.global_seqno != 0).then_some(meta.global_seqno)`), 支持双向遍历 (`next`/`prev`) 与基于文件范围二分查找的 `seek`/`seek_for_prev`, 任何打开或读取错误立即传播到 `status()`.
- `MergingIterator`: 聚合若干内部迭代器 (`L0` 单文件迭代器 + `L1+` `LevelConcatIterator`), 单子节点时直通转发跳过多路比较, 多路时按 `compare_internal_key` 顺序 (`user_key ASC, seq DESC, value_type ASC`) 归并, 支持 `seek_to_first`, `seek_to_last`, `seek`, `seek_for_prev`, `next`, `prev`. 任意子迭代器报错时立即置无效状态并通过 `status()` 暴露.

## 2. KeyMergeProcessor 快照安全状态机

```mermaid
flowchart LR
  In["同一 user_key 版本流 (seq DESC)"] --> Stripe["按 snapshots 划分可见分段"]
  Stripe --> RDel{"同段 RangeTombstone 覆盖"}
  RDel -->|是| Shadow["视为基底 Delete, 停止同段更旧版本"]
  RDel -->|否| Kind{"类型Put / Delete / Merge"}
  Kind -->|Merge| Acc["累积操作数并在遇基底或段末折叠"]
  Kind -->|Put 或 Delete| Base["产出当前分段可见结果并丢弃同段更旧版本"]
  Base --> Filter["最终 Put 执行 CompactionFilter"]
```

- **快照分段隔离**: 设活跃快照序列号升序列表 `snapshots`, 定义分段号 `stripe(seq) = snapshots.partition_point(|&s| s < seq)`. 最早快照 `earliest_snapshot = snapshots.first().copied().unwrap_or(MAX_SEQUENCE)`.
  - 同一分段内仅保留最新可见逻辑结果, 同段更旧版本可安全丢弃;
  - **严禁跨快照边界合并操作数或丢弃墓碑**.
- **`RangeTombstone` 语义**: 若存在覆盖 `user_key` 的 `rseq > point_seq` 且 `stripe(rseq) == stripe(point_seq)`, 该点键被同段范围墓碑掩盖 (等同遇到一个序列号为 `rseq` 的 `Delete` 基底, 触发同段已累积 `Merge` 操作数执行 `full_merge(None, ops)`).
- **`MergeOperator` 折叠契约**:
  - 归并产出顺序为新到旧 (`seq DESC`), 传给 `full_merge` / `partial_merge` 的 `operands` **必须反转为从旧到新** (`seq ASC`).
  - 遇同段 `Put` 基底 -> `full_merge(key, Some(base_val), ops)` -> 输出 `Put` 或 `Delete`;
  - 遇同段 `Delete` / 同段 `RangeTombstone` -> `full_merge(key, None, ops)`;
  - 抵达段末无基底: 若处于最底层且该 `user_key` 后续不再有任何更旧版本, 执行 `full_merge(key, None, ops)`; 否则若 `ops.len() >= 2` 调用 `partial_merge(key, ops)` 合并为单条 `Merge`, 未支持时原样保留.
- **`CompactionFilter` 与防僵尸复活**:
  - 严格在 `MergeOperator` 折叠之后, 对最终产出的 `Put` 调用 `filter_with_reader(output_level, user_key, val, reader)`.
  - 返回 `FilterDecision::Remove` 时: 若为该 `user_key` 最新可见版本, 标记 `removed_latest_put = true` 供编排层在 `SuperVersion` 安装后回调 `CompactionRemovalListener`; 若处于非最底层或下方仍有更旧保留版本, 必须转为同 `seq` 的 `Delete` 墓碑防止下层旧值复活; 若处于最底层且无更旧版本保留, 直接物理丢弃.

## 3. CompactionJob 执行与故障清理

- `CompactionJob::run(self) -> Result<CompactionOutput>`:
  - `TrivialMove`: 直接返回仅包含文件移动 `VersionEdit` 的结果并更新 `Statistics::trivial_moves`.
  - 常规压实: 读取 `ReadOptions { fill_cache: false, verify_checksums: true, .. }`, 单任务直接执行或 `std::thread::scope` 并行执行多个 `SubcompactionRange`.
  - 仅在切换 `user_key` 且当前输出块估算长度 `>= target_file_size_base` 时切分输出 SST, 严禁将同一 `user_key` 拆到两个文件; 触发切分时同步按切分边界 `cut` 裁切待保留的 `RangeTombstone` (`[start, min(end, cut))` 随当前 SST 落盘, 剩余部分 `[max(start, cut), end)` 留待后续 SST), 确保各输出 SST 键范围严格不重叠.
  - 对需保留的 `RangeTombstone` (`!is_bottommost || seq > earliest_snapshot`) 按子任务范围裁切并分片写入对应输出 SST (即使子区间无存活点键也需单独落盘保留墓碑).
  - 任一子任务或落盘失败时, 自动删除本次已创建的全部输出 SST 文件 (`remove_file`), 不留孤儿文件.
