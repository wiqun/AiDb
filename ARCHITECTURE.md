# 系统架构与组件目录

本文件仅描述 `AiDb` **当前生效**的全局架构与 8 组件无环依赖拓扑 (DAG), 不保留历史演进记录.

## 全局架构

- 全局架构按传递约简展示组件层级依赖骨架 (上层可沿有向路径依赖下游), 各组件精确直连依赖与内部契约见对应 `README.md` 及 `specs/`.

```mermaid
flowchart TD
    db --> wal
    db --> memtable
    db --> compaction
    compaction --> manifest
    compaction --> sstable
    sstable --> cache
    wal --> common
    memtable --> common
    manifest --> common
    cache --> common

    classDef orch fill:#e5dbff,stroke:#7950f2,color:#3b1f82
    classDef coord fill:#ffe8cc,stroke:#f76707,color:#7c2d00
    classDef atomic fill:#d0ebff,stroke:#1c7ed6,color:#0b3d70
    classDef base fill:#f1f3f5,stroke:#868e96,color:#343a40

    class db orch
    class compaction coord
    class wal,memtable,manifest,sstable,cache atomic
    class common base
```

> 图例: 紫 = 编排组件 | 橙 = 协同组件 | 蓝 = 原子组件 | 灰 = 基础组件

## 架构不变量

- **单向无环依赖**: 严格遵循 `基础层 -> 原子层 -> 协同层 -> 编排层` 自上而下依赖, 严禁同层互调或反向依赖.
- **纯同步与全仓 Safe Rust**: 启用 `#![forbid(unsafe_code)]`, 不引入 `tokio` 或其他异步运行时, 不内置网络, RESP, Raft, 远端备份或 OTel SDK.
- **零全局可变单例**: 所有 `BlockCache`, `TableCache`, `WriteBufferManager`, 后台线程池, `Statistics` 与 `FileSystem` 均按 `DB` 实例或显式 `Arc` 注入.
- **共享 WAL 多列族隔离**: 单 `DB` 共享 1 条 `WAL` 流, 全局 `SequenceNumber` 与 1 份 `Manifest` 保证跨 `ColumnFamily` 原子写与快照一致; 每个 `ColumnFamily` 独立隔离 `MemTable`, `Version`, `SuperVersion`, 配置与压实回调.
- **目录锁与故障降级**: 数据目录独占 `LOCK` 由 `db` 经 `FileSystem` 直接持有; 后台 Flush/Compaction 遭遇不可恢复 I/O 或损坏错误时 `DB` 立即转入只读故障态 (`BackgroundError`).

## 组件目录

- **调用其他组件时**: 仅需阅读目标组件的 `README.md`.
- **开发或重构某组件时**: 阅读目标组件的 `README.md` 及其 `specs/` 目录.

| 组件名称 | 类型 | 所在路径 | 核心职责边界 | 契约入口 |
| :--- | :--- | :--- | :--- | :--- |
| `common` | 基础组件 | `src/common/` | 类型化 `Error`, 配置模型, 键/32 KiB 帧基元, 同步 `FileSystem`, 原子 `Statistics` 与扩展 Trait | [README.md](./src/common/README.md) |
| `cache` | 原子组件 | `src/cache/` | 分级防扫描污染 `BlockCache` (High-Pri + Midpoint LRU, 无 `RowCache`), `TableCache`, `WriteBufferManager` | [README.md](./src/cache/README.md) |
| `wal` | 原子组件 | `src/wal/` | Batch 级 `BatchRecord` 编解码, 顺序写入与预分配, 流式恢复与尾部自愈, 多 CF WAL 回收 | [README.md](./src/wal/README.md) |
| `memtable` | 原子组件 | `src/memtable/` | 纯 Safe Rust 并发无锁跳表 `MemTable`, `ImmutableMemTable` 与内存级 `RangeTombstone` 索引 | [README.md](./src/memtable/README.md) |
| `manifest` | 原子组件 | `src/manifest/` | 多 CF `Version`/`VersionEdit`/`VersionSet`, 批量原子 `MANIFEST` 落盘轮转与严格 `CURRENT` 恢复 | [README.md](./src/manifest/README.md) |
| `sstable` | 原子组件 | `src/sstable/` | `SSTable` 布局, 全块先验 CRC32C 5B Trailer, 按层压缩, Blocked Bloom, `SstFileWriter` 与读取器 | [README.md](./src/sstable/README.md) |
| `compaction` | 协同组件 | `src/compaction/` | 多信号 Leveled `CompactionPicker`, `CompactionJob`, `TrivialMove`, `Subcompaction`, `MergeOperator` 与 `CompactionFilter` | [README.md](./src/compaction/README.md) |
| `db` | 编排组件 | `src/db/` | `DB` 与 `ColumnFamilyHandle`, `SuperVersion` 无锁读, Safe `WriteThread`, `WriteStall`, 后台线程池, `Checkpoint` 与外部 SST 导入 | [README.md](./src/db/README.md) |
