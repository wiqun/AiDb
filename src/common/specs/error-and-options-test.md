# common: 错误类型与配置 测试说明

本文件对应 [error-and-options.md](./error-and-options.md), 说明 `Error` 体系与 `DbOptions` / `ColumnFamilyOptions` 的单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/error.rs` 与 `src/common/options.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] 默认与测试预设合法性** | 分别调用 `DbOptions::default().validate()`, `DbOptions::for_testing().validate()`, `ColumnFamilyOptions::default().validate()`, `ColumnFamilyOptions::for_testing().validate()` | 全部返回 `Ok(())` |
| **[单元测试] `DbOptions` 非法边界拦截** | 依次构造 `max_open_files < 16`, `max_manifest_size < 64 KiB`, `max_background_flushes == 0`, `max_background_compactions == 0`, `delayed_write_rate_bytes_per_sec == 0` | `validate()` 均返回 `Err(Error::InvalidArgument(_))` |
| **[单元测试] `ColumnFamilyOptions` 非法边界拦截** | 依次构造 `write_buffer_size < 64 KiB`, `max_write_buffer_number < 2`, `min_write_buffer_number_to_merge > max_write_buffer_number`, `block_size < 256`, `max_levels < 2`, `slowdown < trigger`, `stop < slowdown`, `soft_pending > hard_pending`, `tombstone_compaction_ratio <= 0.0` 或 `> 1.0` | `validate()` 均返回 `Err(Error::InvalidArgument(_))` |
| **[单元测试] `CompressionType::Zstd` 门控校验** | 在未启用 `zstd` feature 构建下配置 `compression = CompressionType::Zstd` 或放入 `compression_per_level` | `validate()` 返回 `Err(Error::InvalidArgument(_))` |
| **[单元测试] `serde` 部分字段反序列化** | 仅提供部分 JSON/TOML 配置字段反序列化 `DbOptions` 与 `ColumnFamilyOptions` | 缺失字段自动回填默认值, 跳过字段保留 `None` |
| **[单元测试] `Error` 透传与展示** | 构造 `std::io::Error` 经 `?` 转换为 `Error::Io`, 以及 `Corruption`, `Busy`, `ColumnFamilyDropped`, `BackgroundError` | `From` 转换正确, `Display` 输出清晰可读且不含空上下文 |
