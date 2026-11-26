# manifest 组件

原子元数据版本组件, 维护多 `ColumnFamily` 的 `SSTable` 层级拓扑与批量原子 `MANIFEST` 持久化.

## 1. 职责边界

- **做什么**:
  - 定义 `ColumnFamilyMeta`, `FileMetaData` (含 `global_seqno` 与墓碑/属性摘要), `Version`, 批量 `VersionEdit` 与 `VersionSet`;
  - 复用 `common` 的 32 KiB CRC32C 物理帧落盘批量 `VersionEdit`, 支持并发 Flush/Compaction 元数据合并提交与单次 `fsync`;
  - 超过 `max_manifest_size` 时写出全量快照新文件, 并通过 `CURRENT.tmp` 写入 -> `fsync` -> `rename` -> 目录 `fsync` 原子切换 `CURRENT`;
  - 提供严格 `CURRENT` 启动恢复, 校验 `MANIFEST` 完整性并重建各 CF 初始 `Version` 与文件编号水位.
- **不做什么**:
  - 不读取 `SSTable` 数据块内容, 不执行无 `CURRENT` 的遗留目录盲扫兜底, 不负责文件物理删除调度.

## 2. 依赖关系

- **下游依赖**: [common](../common/README.md).

## 3. 核心对外抽象

- 版本模型: `Version`, `VersionEdit`, `VersionSet`, `ColumnFamilyMeta`, `FileMetaData`
- 编辑记录: `AddFileMeta`, `DeleteFileMeta`, `ColumnFamilyEdit`

## 4. 关联决策与契约状态

- 关联决策: [ADR-0002](../../.agents/adr/0002-multi-instance-and-column-family.md), [ADR-0005](../../.agents/adr/0005-manifest-batch-atomic-versioning.md).
- 组件契约状态: 契约文档 `src/manifest/specs/` 与白盒测试待组件契约阶段补齐.
