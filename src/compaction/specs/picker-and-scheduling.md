# compaction: 多信号挑选与子任务切分规约

定义 `CompactionPicker` 的多信号 Leveled Compaction 评分模型, 动态层目标计算, `TrivialMove` 判定与 `Subcompaction` 区间切分契约. 对应测试见 [picker-and-scheduling-test.md](./picker-and-scheduling-test.md).

## 1. 层目标计算与待压实字节估算

```mermaid
flowchart TD
  Start["输入 Version 与 CF 配置"] --> Dyn{"启用 dynamic_level_bytes"}
  Dyn -->|是| CalcLast["以最后非空层或 max_levels-1 锚定 target"]
  CalcLast --> Back["自底向上按 multiplier 除算并跳过空中间层"]
  Dyn -->|否| Static["L1 = base, L(k+1) = L(k) * multiplier"]
  Back --> Score["计算 L0 双信号与 L1+ 比例评分"]
  Static --> Score
```

- **静态倍增模式 (`level_compaction_dynamic_level_bytes = false`)**:
  - `targets[0] = 0`, `targets[1] = max_bytes_for_level_base`, `targets[i] = targets[i-1] * max_bytes_for_level_multiplier`.
  - `base_level = 1`.
- **动态层目标模式 (`level_compaction_dynamic_level_bytes = true`)**:
  - 自最底层向 `L1` 回推: 最底层目标为 `max(last_level_bytes, max_bytes_for_level_base)`, 逐层除以 `max_bytes_for_level_multiplier`.
  - 第一个推算目标 `< max_bytes_for_level_base` 的层级之前 (含该层) 若为空, 将首个仍需要容纳数据的层级作为 `base_level`, `L0` 直接向 `base_level` 压实, 跳过中间空层. 无论目标字节如何反推, `base_level` 必须严格钳制满足 `base_level <= first_non_empty_level`, 绝不允许 `L0` 跨越非空中间层直接向更深层压实导致新老版本倒置.
- **`estimate_pending_compaction_bytes`**: 汇总 `L0` 超出触发阈值部分及各 `L1+` 超出 `targets[level]` 部分的增量字节 (按放大倍数估算待重写总字节), 供 `WriteStall` 监控使用.

## 2. 多信号评分与选层策略

1. **高优先级大小信号 (score >= 1.0 触发)**:
   - **`L0` 双信号**: `score_l0 = max(l0_files / level0_compaction_trigger, l0_bytes / max_bytes_for_level_base)`. 选中全部可用 L0 文件 (或从最旧未锁文件起扩展重叠闭包), 目标层为 `base_level`.
   - **`L1+` 比例信号**: `score_i = level_bytes / targets[i]`. 选择评分最高且 `>= 1.0` 的层 `L_i`, 从中挑选未锁定的候选文件 (优先最大文件或按轮转起点), 扩展其与同层/目标层 `L_{i+1}` 的重叠文件.
2. **L0 键区间闭包扩张**:
   - L0 文件之间键范围相互重叠. 选定任一 L0 文件后必须循环将所有与当前 `[min_user_key, max_user_key]` 相交的 L0 文件并入输入集合并扩张边界, 防止将新版本推入下层而遗留旧版本在 L0.
   - 若所需输入集合或目标层重叠文件中存在任何已位于 `compacting_files` 集合的文件, 放弃该候选以避免并发冲突.
3. **低优先级补偿信号 (无 score >= 1.0 时触发)**:
   - **墓碑密度**: `file.tombstone_ratio() >= tombstone_compaction_ratio` (`num_entries > 0`).
   - **周期压实**: `periodic_compaction_secs > 0` 且 `now_secs.saturating_sub(file.creation_time_secs) >= periodic_compaction_secs`.
   - 若上述补偿信号命中在最底层 (`max_levels - 1`), `output_level = input_level` (原地压实清理墓碑/旧数据); 否则推向 `input_level + 1`.
4. **手动压实 (`pick_manual_compaction`)**: 按指定 `input_level`, `output_level` 及 `[start, end)` 用户键范围挑选重叠文件集合并检查冲突锁.

## 3. TrivialMove 与 Subcompaction 切分

- **`TrivialMove` 严格 6 条件** (全部满足方可零 I/O 元数据移动):
  1. 压实原因不是 `TombstoneDensity` / `PeriodicCompaction` / `Manual` (或无需语义清理);
  2. `input_level` 仅包含 1 个输入文件, 且 `output_level` 重叠文件数为 0;
  3. 当 `input_level == 0` 时, 该文件不与 L0 其余任何文件重叠;
  4. 该文件不含 `RangeTombstone` (`!file.has_range_tombstones`);
  5. 压缩策略无需变更 (`compression(input_level) == compression(output_level)`);
  6. 未配置 `MergeOperator` 与 `CompactionFilter` (无需语义折叠或过滤).
- **`Subcompaction` 并行切分**:
  - 当总输入字节 `>= subcompaction_min_size` 且 `max_subcompactions > 1` 且输入文件总键范围可切分时, 收集输入文件边界作为候选分割点 (严格按完整 `user_key` 边界切分, 绝不把同一 `user_key` 劈分到两个子任务), 最多生成 `max_subcompactions` 个互不重叠的 `SubcompactionRange { start: Option<Bytes>, end: Option<Bytes> }`.
