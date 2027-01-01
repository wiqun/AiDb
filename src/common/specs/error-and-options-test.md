# common: 错误类型与配置 测试说明

本文件对应 [error-and-options.md](./error-and-options.md), 说明 `Error` 体系与 `DbOptions` / `ColumnFamilyOptions` 的组件白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/error.rs` 与 `src/common/options.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 默认与测试预设合法性` | 分别调用 `DbOptions::default().validate()`, `DbOptions::for_testing().validate()`, `ColumnFamilyOptions::default().validate()`, `ColumnFamilyOptions::for_testing().validate()` | 全部返回 `Ok(())` |
| `[W] `DbOptions` 非法边界拦截` | 依次构造 `max_open_files < 16`, `max_manifest_size < 64 KiB`, `max_background_flushes == 0`, `max_background_compactions == 0`, `delayed_write_rate_bytes_per_sec == 0`, `wal_preallocate_size > max_wal_size` | `validate()` 均返回 `Err(Error::InvalidArgument(_))` |
| `[W] `ColumnFamilyOptions` 非法边界拦截` | 依次构造 `write_buffer_size < 64 KiB`, `max_write_buffer_number < 2`, `min_write_buffer_number_to_merge > max_write_buffer_number`, `block_size < 256`, `max_levels < 2`, `slowdown < trigger`, `stop < slowdown`, `soft_pending > hard_pending`, `tombstone_compaction_ratio <= 0.0` 或 `> 1.0`, `memtable_bloom_ratio < 0.0`/`NaN`/`> 0.25` | `validate()` 均返回 `Err(Error::InvalidArgument(_))`; `memtable_bloom_ratio` 为 `0.0`, `0.02` 与 `0.25` 时通过 |
| `[W] `CompressionType::Zstd` 门控校验` | 在未启用 `zstd` feature 构建下配置 `compression = CompressionType::Zstd` 或放入 `compression_per_level` | `validate()` 返回 `Err(Error::InvalidArgument(_))` |
| `[W] `serde` 部分字段反序列化` | 仅提供部分 JSON/TOML 配置字段反序列化 `DbOptions` 与 `ColumnFamilyOptions` | 缺失字段自动回填默认值 (`memtable_bloom_ratio == 0.0`), 跳过字段保留 `None` |
| `[W] `Error` 透传与展示` | 构造 `std::io::Error` 经 `?` 转换为 `Error::Io`, 以及 `Corruption`, `Busy`, `ColumnFamilyDropped`, `BackgroundError` | `From` 转换正确, `Display` 输出清晰可读且不含空上下文 |
