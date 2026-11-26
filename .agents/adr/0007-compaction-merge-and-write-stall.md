---
status: Accepted
date: 2026-11-26
components: [common, compaction, db]
related: [0001-layered-dag-and-public-api, 0004-sstable-storage-format, 0006-superversion-cache-and-group-commit]
supersedes:
superseded_by:
reason:
---

# ADR-0007: 多信号 Leveled Compaction, MergeOperator 与平滑 Write Stall 背压

## 1. 问题与背景

上层业务负载在以下三方面对存储引擎压实与流控提出刚性要求:
1. 高频使用 `DEL`, `ZREM`, `HDEL`, `LTRIM` 等删除操作产生大量墓碑, 仅靠 `L0` 文件数与层字节数触发 Compaction 无法及时清理墓碑密度过高的 SST, 导致范围扫描退化;
2. `INCR`, `HINCRBY`, `ZINCRBY` 等热 Key 计数更新被迫在上层走 read-modify-write, 放大热点锁竞争与写放大;
3. 传统固定 `sleep` + `10 ms` 轮询式 Write Stall 易引发集群写尾延迟剧烈抖动, 且上层异步调度器缺少非阻塞立即退避的 `no_slowdown` 选项.

## 2. 最终决策

1. **多信号 Leveled Compaction 评分**:
   - **L0 双信号**: 评分取 `max(L0 文件数 / level0_compaction_trigger, L0 总字节 / max_bytes_for_level_base)`, 防止少数超大 L0 文件逃逸触发阈值;
   - **L1+ 动态层目标**: 默认开启 `dynamic_level_bytes`, 按 `level_size / dynamic_target_size` 选分;
   - **墓碑密度与周期压实补偿**: 基于 `SstProperties` 计算 `(num_deletions + num_range_deletions) / num_entries`, 超过 `tombstone_compaction_ratio` (默认 `0.25`) 或文件年龄超过 `periodic_compaction_secs` (默认 `0` 禁用, 可按 CF 开启) 时将该文件纳入低优先级压实候选;
   - 保留无重叠且无需语义清理时的 `TrivialMove`, 以及大任务按 Key 边界并行切分的 `Subcompaction`.
2. **`MergeOperator` 与 `CompactionFilter` 精确语义边界**:
   - `MergeOperator` 提供 `full_merge(key, existing: Option<&[u8]>, operands: &[&[u8]]) -> Result<MergeOutput>` (`Put(Vec<u8>)` / `Delete`) 与可选 `partial_merge(key, operands: &[&[u8]]) -> Option<Vec<u8>>`;
   - **快照安全分段**: Compaction 归并时必须按活跃 `Snapshot` 序列号分段, **严禁跨 `Snapshot` 边界折叠操作数或丢弃墓碑**; 仅当数据已到达最底层且无活跃快照阻挡时, 才允许执行无基底 `full_merge(..., None, operands)` 并物理丢弃删除墓碑;
   - **执行顺序**: 归并期先执行 `MergeOperator` 折叠, 再对产出的最终 `Put` 调用 `CompactionFilter::filter_with_reader`; `CompactionRemovalListener` 严格在 `SuperVersion` 原子安装**之后**后置回调, 确保监听器点查看到最新视图.
3. **四维梯度 Write Stall 与平滑背压**:
   - 监控 4 维压力: 不可变 `MemTable` 数量上限, `WriteBufferManager` 全局内存上限, `L0` 文件数 `slowdown` / `stop` 阈值, `pending_compaction_bytes` 软/硬上限;
   - `Delayed` 阶段采用基于写入字节率的**平滑令牌桶限速**替代固定长睡眠; `Stopped` 阶段阻塞在 `Condvar` 上由 Flush/Compaction 完成事件即时唤醒, 废除 `10 ms` 轮询;
   - `WriteOptions` 提供 `no_slowdown: bool`: 开启后遭遇任何停顿条件时立即返回 `Error::Busy`, 允许上层异步调用方显式退避而不阻塞宿主线程.

## 3. 否决的备选方案

- **备选方案 A: 仅依赖 L0 文件数与层大小触发 Compaction**:
  - **放弃原因**: 无法感知高墓碑密度 SST 与大 L0 文件积累, 导致读路径扫描大量失效记录.
- **备选方案 B: 固定 `sleep` + 轮询式 Write Stall 且无 `no_slowdown`**:
  - **放弃原因**: 固定睡眠与轮询间隔在突发流量下造成锯齿形 P999 延迟毛刺, 阻塞上层线程调度器.
- **备选方案 C: 默认采用 Universal 或 FIFO Compaction**:
  - **放弃原因**: 空间放大与点查/范围查读放大显著高于 Leveled Compaction, 不匹配上层延迟敏感型读写混合负载.

## 4. 影响与妥协代价

- **获得收益**: 墓碑回收与热 Key 盲写累加能力显著提升; 写入背压从粗暴阻塞演进为可平滑流控与可快速失败的工程机制; `Snapshot` 一致性与监听器副作用隔离得到严格保障.
- **妥协与限制**: `MergeOperator` 将部分计算成本从写路径转移到点查与 Compaction 归并路径; `CompactionFilter::filter_with_reader` 在归并期间点查会带来额外读开销, 需由上层实现控制局部缓存与轻量化.
