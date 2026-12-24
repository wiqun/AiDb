# db 组件

顶层编排组件, 协调 `WAL`, `MemTable`, `SSTable`, `Manifest` 与 `Compaction` 形成纯同步嵌入式引擎闭环.

## 1. 职责边界

- **做什么**:
  - 管理 `DB` 生命周期与独占目录 `LOCK`, 维护默认 CF `"default"` (`cf_id = 0`) 与动态 `ColumnFamilyHandle` 增删及延迟物理清理;
  - 驱动纯 Safe Rust `WriteThread` 两阶段流水线与 Group Commit 写入管线, 跨 CF 原子 `WriteBatch` 提交, 以及四维 `WriteStall` 令牌桶/条件等待背压 (`no_slowdown`);
  - 通过每 CF 原子指针发布的 `SuperVersion` 与 `CommittedSequence` 提供无大锁 MVCC 点查 (`get`, `get_pinned`, `multi_get`, `key_exists`), `Snapshot` 与双向 `DBIterator`;
  - 驱动事件驱动的独立 Flush/Compaction 线程池, 批量原子 `Manifest` 提交, `SuperVersion` 安装后的 `CompactionRemovalListener` 后置回调, `BackgroundError` 只读故障降级, `Checkpoint` 硬链接目录快照, `ingest_external_file` 与 `delete_files_in_range_cf` 区间整文件卸载.
- **不做什么**:
  - 不内置网络监听, RESP 协议, Raft 共识, 异步运行时, 远端备份管理或 OTel SDK 绑定.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md), [cache](../cache/README.md), [wal](../wal/README.md), [memtable](../memtable/README.md), [manifest](../manifest/README.md), [sstable](../sstable/README.md), [compaction](../compaction/README.md).

## 3. 核心对外抽象

- 引擎与句柄: `DB`, `ColumnFamilyDescriptor`, `ColumnFamilyHandle`, `DBSharedResources`, `WriteBatch`, `Snapshot`, `DBIterator`, `PinnableSlice`, `StorageMetrics`, `CfMetrics`, `CfLevelMetrics`
- 持久化屏障: `DB::flush_cfs`, `DB::flush_all_cfs`, `DB::flushed_sequence_cf`, `DB::durable_sequence`
- 快照与导入: `Checkpoint`, `IngestExternalFileOptions`

## 4. 关联决策与详细契约导航

- 关联决策: [分层 DAG ADR-0001](../../.agents/adr/0001-layered-dag-and-public-api.md), [多实例/CF ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [WAL 恢复 ADR-0003](../../.agents/adr/0003-wal-batch-framing-and-recovery.md), [Manifest 原子提交 ADR-0005](../../.agents/adr/0005-manifest-batch-atomic-versioning.md), [SuperVersion ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md), [压实与背压 ADR-0007](../../.agents/adr/0007-compaction-merge-and-write-stall.md), [Reader 回收 ADR-0008](../../.agents/adr/0008-sst-reader-cache-and-deferred-file-gc.md), [自适应写线程 ADR-0009](../../.agents/adr/0009-adaptive-write-thread-and-nonblocking-write-path.md), [无锁读优化 ADR-0010](../../.agents/adr/0010-prefix-bloom-parsed-cache-and-lockfree-read.md), [区间卸载 ADR-0011](../../.agents/adr/0011-range-file-unloading.md), [流水线写入 ADR-0016](../../.agents/adr/0016-pipelined-write-wal-wire-format-and-flush-merge.md), [直索引零拷贝 ADR-0017](../../.agents/adr/0017-direct-superversion-readers-and-zero-copy-iter.md), [批量读原语 ADR-0019](../../.agents/adr/0019-batch-read-fs-and-direct-io-adapter.md).
- 无锁读视图与读路径规约: [specs/superversion-and-read-path.md](./specs/superversion-and-read-path.md) | 对应组件白盒: [specs/superversion-and-read-path-test.md](./specs/superversion-and-read-path-test.md)
- 写入管线与四维背压规约: [specs/write-pipeline-and-stall.md](./specs/write-pipeline-and-stall.md) | 对应组件白盒: [specs/write-pipeline-and-stall-test.md](./specs/write-pipeline-and-stall-test.md)
- 生命周期, 后台与运维规约: [specs/lifecycle-bg-and-ops.md](./specs/lifecycle-bg-and-ops.md) | 对应组件白盒: [specs/lifecycle-bg-and-ops-test.md](./specs/lifecycle-bg-and-ops-test.md)
