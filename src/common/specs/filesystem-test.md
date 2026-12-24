# common: 同步文件系统与故障注入抽象 测试说明

本文件对应 [filesystem.md](./filesystem.md), 说明 `PosixFs` 与 `FaultFs` 的组件白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/fs_tests.rs`, `src/common/fault_fs.rs` 底部 `#[cfg(test)] mod tests` 与公共测试包装 `src/common/test_util.rs`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `PosixFs` 并发随机读与短读` | 写入 `16 KiB` 测试文件后多线程并发调用 `read_exact_at`; 在越界偏移处读取 | 并发读内容完全一致; 越界短读返回 `Err(Error::Io(_))` (`UnexpectedEof`) |
| `[W] `PosixFs`/`FileSystem` 批量读顺序与逐项错误隔离` | 对 `16 KiB` 文件以混合有效/越界 `ReadSpan` 调用 `read_multi_at`; 跨两个文件交错发起 `FileSystem::read_multi_at` 请求 | 返回结果数量与请求顺序严格一致, 各有效项字节准确, 越界项单独返回 `Err(Error::Io(_))` 不影响其它项 |
| `[W] `FileSystem` 单请求与同文件批量读快路径` | 单请求及同文件三个 `ReadSpan` 调用 `FileSystem::read_multi_at` | 返回逐项结果与顺序精确一致 |
| `[W] `PosixFs` 相邻/重叠 `ReadSpan` 合并与越界回退` | 对 `16 KiB` 文件以相邻, 重叠, 零长度与越界 `ReadSpan` 交错调用 `read_multi_at` | 相邻/重叠请求合并读取后按原索引切片一致, 零长度返回空 `Bytes`, 越界项单独返回 `Err(Error::Io(_))` 不影响其它项 |
| `[W] `FaultFs` 批量读损坏注入与逐项失败` | 配置 `InjectReadCorruption` 后对含损坏偏移, 正常偏移与越界偏移的请求调用 `read_multi_at` | 损坏项按 `xor_mask` 翻转目标字节, 正常项原样返回, 越界项单独返回 `Err(Error::Io(_))` |
| `[W] `PosixFs` 排他锁互斥与释放` | 对同一目录 `LOCK` 连续两次调用 `lock_exclusive`, 随后 `Drop` 第一个锁再重新加锁 | 第二次调用返回 `Err(Error::Busy(_))`; 释放首个锁后重新加锁成功 |
| `[W] `PosixFs` 原子重命名与硬链接` | 写入临时文件 -> `sync_all` -> `rename` 覆盖目标 -> `sync_dir`; 对文件执行 `hard_link` 并删除源文件 | 目标内容原子替换; 删除源文件后硬链接副本仍可完整读取 |
| `[W] `FaultFs` 部分写与 `ENOSPC`` | 配置 `FailAfterBytes { limit_bytes: 100, partial_write: true }` 写入 `256B` | `write_all` 返回 `Err(Error::Io(_))`, 且下层文件实际落盘恰好 `100B` (torn write) |
| `[W] `FaultFs` 读比特翻转与 `sync` 失败` | 配置 `InjectReadCorruption` 读取目标偏移; 配置 `FailOnSync` 调用 `sync_all` | 读取字节按 `xor_mask` 翻转; `sync_all` 返回 `Err(Error::Io(_))` |
| `[W] `FaultFs` 断电丢失未刷盘尾数据` | 配置 `DropUnsyncedOnCrash`, 写入 `100B` 并 `sync_all`, 再写入 `50B` 不 `sync`, 触发 `simulate_crash()` | 重新打开读取文件长度严格回退为 `100B` |
| `[W] PosixWritableFile::allocate 预零并保持游标` | 新建可写文件后调用 `allocate(128 KiB)` 再顺序写入头部并 `sync_all` | 文件逻辑长度 `128 KiB`, 实际块分配不小于长度, 头部数据完整且其余区域全零, 写入游标从头开始 |
