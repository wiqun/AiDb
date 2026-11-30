# compaction: 多信号挑选与子任务切分 测试说明

本文件对应 [picker-and-scheduling.md](./picker-and-scheduling.md), 说明 L0 双信号与闭包扩张, 动态层目标, 墓碑密度/周期/手动压实, `TrivialMove` 与 `Subcompaction` 切分的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/compaction/picker.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test compaction::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] L0 文件数与总字节双信号触发` | 构造 L0 文件数达标, 或文件数未达标但总字节超过 `max_bytes_for_level_base` 的版本 | 两种情况均准确触发 L0 Compaction |
| `[W] L0 重叠闭包扩张与在途冲突跳过` | 构造链式重叠 L0 文件 (`[a, c]`, `[b, e]`, `[d, f]`) 及独立文件 `[x, z]`, 并标记部分文件为压实中 | 选中 `[a, c]` 时闭包扩张自动纳入 `[b, e]` 与 `[d, f]`; 若任一文件在途压实则安全跳过该候选 |
| `[W] 动态层目标跳过空层与非空钳制` | 开启 `level_compaction_dynamic_level_bytes`, 分别构造仅最底层非空与 `L1`+`L4` 均非空场景 | 仅最底层非空时 `L0` 直压 `base_level`; `L1` 非空时 `base_level` 钳制为 `1`; 关闭时回退静态倍增 |
| `[W] 待压实字节估算` | 构造 L0 与 L1 超出目标阈值的 `Version` | 返回非零估算值且随超限字节数单调递增 |
| `[W] 墓碑密度与周期补偿压实` | 大小信号未超限, 构造高墓碑比例或超 `periodic_compaction_secs` 文件 (含最底层) | 分别触发 `TombstoneDensity` 与 `PeriodicCompaction`; 命中在最底层时 `output_level == input_level` |
| `[W] 手动范围压实` | 指定 `input_level`, `output_level` 与 `[start, end)` 键范围 | 准确挑选出所有与目标区间重叠的输入层与输出层文件 |
| `[W] TrivialMove 准入与降级条件` | 构造无重叠单文件, 分别叠加 `has_range_tombstones`, 目标层重叠, `MergeOperator`/`CompactionFilter` 或跨层压缩不同 | 仅纯洁无重叠单文件返回 `is_trivial_move == true`; 满足任一禁用条件均降级为 `false` |
| `[W] Subcompaction 键边界切分` | 构造总字节超 `subcompaction_min_size` 的多文件任务 | 子区间首尾严格衔接 (`prev.end == next.start`), 同一 `user_key` 不跨子任务分裂 |
