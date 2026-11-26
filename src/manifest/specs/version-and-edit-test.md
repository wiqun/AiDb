# manifest: 多列族版本模型与增量编辑 测试说明

本文件对应 [version-and-edit.md](./version-and-edit.md), 说明 `FileMetaData`, `Version` 与 `VersionEdit` 的单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/manifest/version.rs` 与 `src/manifest/edit.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test manifest::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] `FileMetaData` 墓碑率与键提取** | 构造含 `num_entries = 100`, `num_deletions = 20`, `num_range_deletions = 5` 与零条目空元数据 | `tombstone_ratio()` 精确返回 `0.25` 与 `0.0`; `smallest_user_key`/`largest_user_key` 剥离 8B 内部编码后缀 |
| **[单元测试] `Version` 层排序与 `apply_edits`** | 向 `L0` 乱序添加 `file_number = 1, 5, 3`, 向 `L1` 乱序添加 `smallest_user_key = "m", "a", "z"`, 并删除指定文件 | `L0` 按 `5, 3, 1` 降序; `L1` 按 `"a", "m", "z"` 升序; 越界 `level` 返回 `Err(Error::InvalidArgument(_))` |
| **[单元测试] `VersionEdit` 全 9 种 Tag 往返** | 构造覆盖 `NextFileNumber`, `LastSequence`, `PrevLogNumber`, `ColumnFamilyLogNumber`, `ColumnFamilyFlushedSeq`, `CreateColumnFamily`, `DropColumnFamily`, `AddFile`, `DeleteFile` 的 `VersionEdit` | `encode` -> `decode` 全字段精确相等 |
| **[单元测试] `VersionEdit::merge_from` 合并语义** | 将两个并发 `VersionEdit` (分别包含增删文件, 单调序列号/文件号更新与不同 CF log_number) 合并 | 水位字段取最大/最新有效值, 文件与列族列表完整聚合 |
| **[单元测试] 非法编码与越界拦截** | 注入未知 Tag `99`, 截断载荷, 非法 UTF-8 列族名或 `last_sequence = 1 << 56` / `cf_flushed_seq = 1 << 56` | `decode` 一律返回 `Err(Error::Corruption(_))` |
