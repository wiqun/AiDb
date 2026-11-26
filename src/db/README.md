# db 组件

顶层编排组件, 协调 `WAL`, `MemTable`, `SSTable`, `Manifest` 与 `Compaction` 形成纯同步嵌入式引擎闭环.

## 1. 职责边界

- **做什么**:
  - 管理 `DB` 生命周期与独占目录 `LOCK`, 维护默认 CF `"default"` (`cf_id = 0`) 与动态 `ColumnFamilyHandle` 增删及延迟物理清理;
  - 驱动纯 Safe Rust `WriteThread` Group Commit 写入管线, 跨 CF 原子 `WriteBatch` 提交, 以及四维 `WriteStall` 令牌桶/`Condvar` 背压 (`no_slowdown`);
  - 通过每 CF `arc-swap` 发布的 `SuperVersion` 与 `CommittedSequence` 提供无大锁 MVCC 点查 (`get`, `get_pinned`, `multi_get`, `key_exists`), `Snapshot` 与双向 `DBIterator`;
  - 驱动事件驱动的独立 Flush/Compaction 线程池, Manifest 并发合并提交, `SuperVersion` 安装后的 `CompactionRemovalListener` 后置回调, `BackgroundError` 只读故障降级, `Checkpoint` 硬链接目录快照与 `ingest_external_file`.
- **不做什么**:
  - 不内置网络监听, RESP 协议, Raft 共识, 异步运行时, 远端备份管理或 OTel SDK 绑定.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md), [cache](../cache/README.md), [wal](../wal/README.md), [memtable](../memtable/README.md), [manifest](../manifest/README.md), [sstable](../sstable/README.md), [compaction](../compaction/README.md).

## 3. 核心对外抽象

- 引擎与句柄: `DB`, `ColumnFamilyDescriptor`, `ColumnFamilyHandle`, `DBSharedResources`, `WriteBatch`, `Snapshot`, `DBIterator`, `PinnableSlice`
- 快照与导入: `Checkpoint`, `IngestExternalFileOptions`

## 4. 关联决策与契约文档

- 关联决策: [ADR-0001](../../.agents/adr/0001-layered-dag-and-public-api.md), [ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [ADR-0005](../../.agents/adr/0005-manifest-batch-atomic-versioning.md), [ADR-0006](../../.agents/adr/0006-superversion-cache-and-group-commit.md), [ADR-0007](../../.agents/adr/0007-compaction-merge-and-write-stall.md).
- 无锁读视图与读路径: [superversion-and-read-path](./specs/superversion-and-read-path.md) | [白盒测试](./specs/superversion-and-read-path-test.md)
- 写入管线与四维背压: [write-pipeline-and-stall](./specs/write-pipeline-and-stall.md) | [白盒测试](./specs/write-pipeline-and-stall-test.md)
- 生命周期, 后台与运维: [lifecycle-bg-and-ops](./specs/lifecycle-bg-and-ops.md) | [白盒测试](./specs/lifecycle-bg-and-ops-test.md)
