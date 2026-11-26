# common: 同步文件系统与故障注入抽象 测试说明

本文件对应 [filesystem.md](./filesystem.md), 说明 `PosixFs` 与 `FaultFs` 的单元及组件测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/fs.rs` 与 `src/common/fault_fs.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] `PosixFs` 并发随机读与短读** | 写入 `16 KiB` 测试文件后多线程并发调用 `read_exact_at`; 在越界偏移处读取 | 并发读内容完全一致; 越界短读返回 `Err(Error::Io(_))` (`UnexpectedEof`) |
| **[单元测试] `PosixFs` 排他锁互斥与释放** | 对同一目录 `LOCK` 连续两次调用 `lock_exclusive`, 随后 `Drop` 第一个锁再重新加锁 | 第二次调用返回 `Err(Error::Busy(_))`; 释放首个锁后重新加锁成功 |
| **[单元测试] `PosixFs` 原子重命名与硬链接** | 写入临时文件 -> `sync_all` -> `rename` 覆盖目标 -> `sync_dir`; 对文件执行 `hard_link` 并删除源文件 | 目标内容原子替换; 删除源文件后硬链接副本仍可完整读取 |
| **[组件测试] `FaultFs` 部分写与 `ENOSPC`** | 配置 `FailAfterBytes { limit_bytes: 100, partial_write: true }` 写入 `256B` | `write_all` 返回 `Err(Error::Io(_))`, 且下层文件实际落盘恰好 `100B` (torn write) |
| **[组件测试] `FaultFs` 读比特翻转与 `sync` 失败** | 配置 `InjectReadCorruption` 读取目标偏移; 配置 `FailOnSync` 调用 `sync_all` | 读取字节按 `xor_mask` 翻转; `sync_all` 返回 `Err(Error::Io(_))` |
| **[组件测试] `FaultFs` 断电丢失未刷盘尾数据** | 配置 `DropUnsyncedOnCrash`, 写入 `100B` 并 `sync_all`, 再写入 `50B` 不 `sync`, 触发 `simulate_crash()` | 重新打开读取文件长度严格回退为 `100B` |
