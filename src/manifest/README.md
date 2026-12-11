# manifest 组件

原子元数据版本组件, 维护多 `ColumnFamily` 的 `SSTable` 层级拓扑与批量原子 `MANIFEST` 持久化.

## 1. 职责边界

- **做什么**:
  - 定义 `DEFAULT_CF_ID` (`0`), `FileMetaData` (含 `global_seqno` 与墓碑/属性摘要), 不可变 `Version`, `ColumnFamilyMeta` 与 9-Tag TLV `VersionEdit`;
  - 复用 `common` 的 `32 KiB` CRC32C 物理帧落盘批量 `VersionEdit`, 严格遵守「先校验 -> 单次刷盘 -> 再切内存」原子语义;
  - 超过 `max_manifest_size` 时写出全量快照新文件并通过 `CURRENT.tmp -> sync_all -> rename -> sync_dir` 原子切换 `CURRENT`;
  - 提供严格 `CURRENT` 启动恢复 (仅末条记录物理尾部截断自愈, 缺失 `CURRENT` 或中间损坏硬报 `Error::Corruption`), 以及多 CF WAL 回收水位与孤儿文件查询.
- **不做什么**:
  - 不读取 `SSTable` 数据块内容, 不反向依赖 `sstable` 或 `cache`, 不执行无 `CURRENT` 目录盲扫兜底.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 版本模型: `DEFAULT_CF_ID`, `DEFAULT_CF_NAME`, `FileMetaData`, `Version`, `ColumnFamilyMeta`
- 增量与集合: `CreateColumnFamilyEdit`, `VersionEdit`, `ManifestConfig`, `VersionSet`

## 4. 关联决策与详细契约导航

- 关联决策: [多实例/CF ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [原子持久化 ADR-0005](../../.agents/adr/0005-manifest-batch-atomic-versioning.md), [非阻塞写路径 ADR-0009](../../.agents/adr/0009-adaptive-write-thread-and-nonblocking-write-path.md), [fdatasync 默认 ADR-0016](../../.agents/adr/0016-pipelined-write-wal-wire-format-and-flush-merge.md).
- 多列族版本模型与增量编辑规约: [specs/version-and-edit.md](./specs/version-and-edit.md) | 对应组件白盒: [specs/version-and-edit-test.md](./specs/version-and-edit-test.md)
- 版本集合持久化, 合并提交与原子轮转规约: [specs/version-set-and-rotation.md](./specs/version-set-and-rotation.md) | 对应组件白盒: [specs/version-set-and-rotation-test.md](./specs/version-set-and-rotation-test.md)
