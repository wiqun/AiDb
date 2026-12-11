# compaction 组件

协同压实组件, 负责 Leveled Compaction 多信号文件挑选, 多路归并执行, `MergeOperator` 折叠与 `CompactionFilter` 过滤.

## 1. 职责边界

- **做什么**:
  - 实现 `CompactionPicker` 多信号评分: `L0` 文件数与总字节双信号, `L1+` `dynamic_level_bytes` 层目标, 以及基于 `SstProperties` 的墓碑密度与周期压实补偿;
  - 判定单文件无重叠且无需语义处理时的 `TrivialMove`, 以及大任务按 Key 边界并行切分的 `Subcompaction`;
  - 执行 `CompactionJob` 多路归并, 严格按 `Snapshot` 序列边界分段调用 `MergeOperator` (`full_merge`/`partial_merge`), 先折叠再执行 `CompactionFilter::filter_with_reader`;
  - 收集被过滤移除的最新 `Put` 键集合与 `VersionEdit` 变更清单返回编排层安装.
- **不做什么**:
  - 不管理后台线程池生命周期, 不直接写 `MANIFEST`, 不在归并热路径回调 `CompactionRemovalListener`.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md), [sstable](../sstable/README.md), [manifest](../manifest/README.md).

## 3. 核心对外抽象

- 挑选与调度: `CompactionPicker`, `CompactionReason`, `CompactionTask`, `SubcompactionRange`
- 归并执行: `LevelConcatIterator`, `MergingIterator`, `KeyMergeProcessor`, `CompactionExecutionContext`, `CompactionJob`, `CompactionOutput`

## 4. 关联决策与详细契约导航

- 关联决策: [归并过滤 ADR-0007](../../.agents/adr/0007-compaction-merge-and-write-stall.md), [Reader 缓存 ADR-0008](../../.agents/adr/0008-sst-reader-cache-and-deferred-file-gc.md), [堆归并零拷贝 ADR-0017](../../.agents/adr/0017-direct-superversion-readers-and-zero-copy-iter.md).
- 多信号挑选与子任务切分规约: [specs/picker-and-scheduling.md](./specs/picker-and-scheduling.md) | 对应组件白盒: [specs/picker-and-scheduling-test.md](./specs/picker-and-scheduling-test.md)
- 归并执行, 合并算子与过滤规约: [specs/job-merge-and-filter.md](./specs/job-merge-and-filter.md) | 对应组件白盒: [specs/job-merge-and-filter-test.md](./specs/job-merge-and-filter-test.md)
