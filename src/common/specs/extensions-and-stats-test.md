# common: 扩展回调, 内部迭代器与原子指标 测试说明

本文件对应 [extensions-and-stats.md](./extensions-and-stats.md), 说明扩展 Trait 默认契约与无锁 `Statistics` 的单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/extensions.rs` 与 `src/common/statistics.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] `MergeOperator` 默认行为与顺序** | 实现仅覆盖 `full_merge` 的计数加法 `MergeOperator`, 依次传入 `existing = Some(10)` 与 `operands = [+1, +2]` 及 `Delete` 结果 | `partial_merge` 默认返回 `Ok(None)`; `full_merge` 按旧到新顺序折叠产出 `MergeOutput::Put(13)` |
| **[单元测试] `CompactionFilter` 默认透传与键边界** | 构造仅实现 `filter` 的过滤器并调用 `filter_with_reader`, 传入 `user_key` (不含 8B 尾缀) 与 Mock `CompactionPointReader` | `filter_with_reader` 默认透传 `filter` 返回预期 `FilterDecision` |
| **[单元测试] `AtomicHistogram` 并发精度与分位数** | 8 线程并发调用 `record(us)` 写入已知分布样本 (含 `0`, 中位数与超大溢出值), 计算 `p50`, `p99`, `max` | 无数据竞争, 总样本数精确匹配且分位数落在对应桶区间内 |
| **[单元测试] `Statistics` 快照与实例隔离** | 构造两个独立 `Statistics` 实例分别累加不同 `DbOp` 与 `WriteStallKind`, 调用 `snapshot()` | 各自 `StatsSnapshot` 数值互不干扰, 满足实例级完全隔离 |
