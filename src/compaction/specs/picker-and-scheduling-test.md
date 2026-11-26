# 多信号挑选与子任务切分白盒测试计划

针对 [picker-and-scheduling.md](./picker-and-scheduling.md) 的多信号评分, 闭包扩张, 动态层目标, 补偿压实, `TrivialMove` 与 `Subcompaction` 切分建立白盒验证.

## 1. L0 双信号与闭包扩张测试

- `picker_l0_dual_signal_file_count_and_bytes`: 验证 L0 文件数达到 `level0_compaction_trigger` 时触发 `Level0FileCount`; L0 文件数未达标但总字节达到 `max_bytes_for_level_base` 时同样触发 L0 Compaction.
- `picker_l0_overlap_closure_and_conflict_skip`: 构造多个相互重叠的 L0 文件 (`[a, c]`, `[b, e]`, `[d, f]`) 及独立文件 `[x, z]`, 验证选取 `[a, c]` 时闭包扩张自动纳入 `[b, e]` 与 `[d, f]`; 若其中任意文件已在 `compacting_files` 中则安全跳过该候选.

## 2. 动态层目标与 L1+ 挑选测试

- `picker_dynamic_level_bytes_skips_empty_levels`: 开启 `level_compaction_dynamic_level_bytes`, 当仅最底层有数据时验证 `base_level` 指向较深非空前导层, L0 直接跳层压实到 `base_level`; 同时构造 `L1` 与 `L4` 均非空场景, 验证 `base_level` 被严格钳制为 `1` 不跨越非空中间层; 关闭时回退静态倍增 `targets`.
- `picker_estimate_pending_compaction_bytes`: 构造 L0 与 L1 超阈值版本, 验证 `estimate_pending_compaction_bytes` 返回非零且随超限字节单调增长.

## 3. 墓碑密度, 周期压实与手动压实测试

- `picker_tombstone_ratio_and_periodic_compaction`: 在无大小信号超限时, 验证墓碑比例达到 `tombstone_compaction_ratio` 触发 `CompactionReason::TombstoneDensity`; 文件年龄超过 `periodic_compaction_secs` 触发 `CompactionReason::PeriodicCompaction`; 命中在最底层时 `output_level == input_level`.
- `picker_manual_compaction_range_selection`: 指定 `input_level`, `output_level` 与 `[start, end)` 范围, 验证准确挑选重叠输入与目标文件.

## 4. TrivialMove 与 Subcompaction 切分测试

- `picker_trivial_move_conditions`: 验证单文件无重叠且无墓碑/回调时 `is_trivial_move == true`; 一旦存在 `has_range_tombstones`, 目标层有重叠, 配置了 `MergeOperator`/`CompactionFilter` 或跨层压缩策略不同, 均降级为 `is_trivial_move == false`.
- `picker_subcompaction_splits_at_user_key_boundaries`: 构造总字节超过 `subcompaction_min_size` 的多文件任务, 验证生成的 `SubcompactionRange` 覆盖全区间且相邻子区间首尾严格衔接 (`prev.end == next.start`), 同一 `user_key` 不会跨子任务分裂.
