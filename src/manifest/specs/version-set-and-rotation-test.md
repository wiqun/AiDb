# manifest: 版本集合持久化, 合并提交与原子轮转 测试说明

本文件对应 [version-set-and-rotation.md](./version-set-and-rotation.md), 说明 `VersionSet` 的持久化, 轮转与 `FaultFs` 故障恢复测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/manifest/version_set.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test manifest::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] 创建, 批量提交与重启恢复** | `create_new` 后经 `log_and_apply_batch` 创建新 CF, 添加多层级 `SST` (含 `global_seqno`), 更新 `log_number`/`cf_flushed_seqs` 与删 CF, 调用 `advance_next_file_number` 再 `recover` | 恢复后的 `Version`, 存活 CF 列表, `flushed_seq`, `min_log_number`, `coldest_cf_for_wal`, `live_file_numbers` 与 `last_sequence` 完全一致, 且推进后文件号严格单调递增 |
| **[单元测试] 非法列族操作拦截** | 尝试删除 `DEFAULT_CF_ID (0)` 或向已删除/不存在的 `cf_id` 添加文件 | 返回 `Err(Error::InvalidArgument(_))` 或 `Err(Error::ColumnFamilyDropped(_))`, 不写磁盘 |
| **[组件测试] 自动快照轮转与旧文件清理** | 设置较小的 `max_manifest_size`, 连续提交直至触发轮转 | 生成新 `MANIFEST-*`, 清理旧 `MANIFEST`, `CURRENT` 指向新文件且重启 `recover` 完整保留各 CF `flushed_seq` 与全部状态 |
| **[组件测试] `FaultFs` 落盘与重命名失败回滚** | 1) 对 `MANIFEST` 注入 `FailOnSync`; 2) 轮转时对 `CURRENT` 注入 `FailOnRename` | 1) 内存 `Version` 保持原样不撕裂; 2) 旧 `CURRENT` 仍指向有效 `MANIFEST` 且可正常 `recover` |
| **[组件测试] `FaultFs` 末尾 torn edit 自愈 vs 缺失 `CURRENT` / 中间坏块** | 1) 末条 `MANIFEST` 记录写入半截; 2) 删除 `CURRENT` 或中间比特翻转 | 1) `recover` 自动截断自愈并恢复前序状态; 2) 返回 `Err(Error::Corruption(_))` |
