# 归并执行, 合并算子与过滤白盒测试计划

针对 [job-merge-and-filter.md](./job-merge-and-filter.md) 的多路归并, 快照分段, `MergeOperator`, `CompactionFilter` 与 `CompactionJob` 端到端故障恢复建立白盒验证.

## 1. 多路归并与区间串联测试

- `merging_iter_merges_multiple_streams_and_versions`: 构造 3 路有序流 (包含同 `user_key` 不同序列号), 验证 `MergingIterator` 的全量正反遍历, `seek` 与 `seek_for_prev` 严格遵循 `compare_internal_key` 序.
- `level_concat_iter_crosses_files_and_propagates_errors`: 构造 3 个互不重叠的有序 SST, 验证 `LevelConcatIterator` 无缝跨文件遍历与 `seek`, 并在 `FaultFs` 注入读取损坏时通过 `status()` 准确暴露错误.
- `level_concat_iter_uses_reader_cache_and_isolates_global_seqno`: 验证 `LevelConcatIterator::with_reader_cache` 复用 `SstReaderCache` 打开句柄且相邻文件不会泄漏 `global_seqno`.

## 2. KeyMergeProcessor 状态机测试

- `snapshot_stripes_preserve_visible_versions_and_drop_shadowed`: 多版本跨越多个快照边界时, 验证每个分段保留最新可见记录, 同段旧版本被清理.
- `bottommost_drops_delete_only_below_earliest_snapshot`: 验证最底层下 `seq <= earliest_snapshot` 的 `Delete` 物理丢弃, `seq > earliest_snapshot` 的 `Delete` 保留, 非最底层一律保留.
- `range_tombstone_shadows_same_stripe_points_only`: 验证同分段 `RangeTombstone` 掩盖旧点键并可触发同段 `Merge` 折叠, 跨快照点键不受影响.
- `merge_operator_full_and_partial_merge_respect_snapshot_and_bottommost`: 验证 `operands` 按从旧到新 (`seq ASC`) 传参, `full_merge` 返回 `Put` / `Delete`, 非最底层及跨快照边界仅在同段内 `partial_merge`.
- `merge_then_filter_and_anti_zombie_tombstone`: 验证先折叠后过滤 (`filter_with_reader`); 最新版本移除置 `removed_latest_put = true`; 非最底层移除转为 `Delete` 防僵尸复活, 最底层移除直接丢弃.

## 3. CompactionJob 端到端与故障测试

- `job_trivial_move_produces_metadata_only_edit`: 验证 `TrivialMove` 不重写 SST 文件且产出的 `VersionEdit` 准确从原层删减并添加到目标层.
- `job_end_to_end_merge_snapshot_filter_and_removal_list`: 端到端构造包含多 `L0` + `L1` SST, 快照, `MergeOperator` 与 `CompactionFilter::filter_with_reader` 的 `CompactionJob`, 验证输出文件, 数据折叠结果与 `removed_latest_puts` 清单完全正确.
- `job_subcompaction_parallel_outputs_disjoint_sorted_files`: 验证多 `SubcompactionRange` 并行执行生成按 `user_key` 严格有序且互不重叠的多个输出 SST, 且同一 `user_key` 不跨文件.
- `job_cleans_orphan_files_on_fault_fs_failure`: 通过 `FaultFs` 注入写入/刷盘错误, 验证 `CompactionJob::run` 返回错误且所有已生成的临时输出 SST 被自动清理.
- `job_range_tombstone_preservation_and_bottommost_drop`: 验证空点键场景下非最底层 `RangeTombstone` 仍安全落盘保留, 最底层过期 `RangeTombstone` 正确裁切丢弃.
