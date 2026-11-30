# db: 写入管线与四维 WriteStall 测试说明

本文件对应 [write-pipeline-and-stall.md](./write-pipeline-and-stall.md), 说明四维梯度 `WriteStall` 背压, 平滑令牌桶, 纯 Safe Rust `WriteThread` 组提交与跨列族原子写批的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/db/write_stall.rs`, `src/db/write_thread.rs` 底部 `#[cfg(test)] mod tests` 及 `src/db/tests.rs`.
- **按需执行命令**:

```sh
cargo test db::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 四维压力信号与 `Stop` 优先级` | 分别模拟 `MemTable`, `WriteBufferManager`, `L0Files`, `PendingCompactionBytes` 达软/硬阈值 | 准确区分 `None`, `Delay`, `Stop` 及 `WriteStallKind`, 且 `Stop` 优先级高于 `Delay` |
| `[W] `no_slowdown` 立即返回 `Error::Busy`` | 在 `Delay` 与 `Stop` 状态下设置 `WriteOptions::no_slowdown = true` 提交写入 | 不阻塞立即返回 `Error::Busy` 并递增 `write_stall_no_slowdown_rejects` |
| `[W] `Stop` 阻塞与 `Condvar` 即时唤醒` | 线程阻塞于 `Stop` 后调用 `notify_progress()` 或设置 `BackgroundError` | 阻塞线程立即被 `Condvar` 唤醒 (若为 `BackgroundError` 则返回对应错误) |
| `[W] `Delay` 平滑令牌桶限速` | 在 `Delay` 阶段按固定 `delayed_write_rate` 连续扣减写字节令牌 | 施加平滑限速等待并准确累计 `write_stall_delayed_bytes` |
| `[W] `WriteThread` 组提交合并与错误广播` | 多线程并发提交写批, 以及模拟 Leader 执行失败场景 | Leader 合并批按序分配 `SequenceNumber` 并唤醒全部 Follower; Leader 失败时错误准确传播且队列不卡死 |
| `[W] 独占屏障, 单写直通与并行派发` | 高并发写入期间穿插独占屏障; 测试无竞争直通与多槽位并行写入 | 独占屏障永不被跳过且严格串行于写组之外; 并行派发末位完成者交接后队列持续可用 |
| `[W] 跨 `ColumnFamily` 原子 `WriteBatch` 与并发写` | 构造跨越多个列族的原子 `WriteBatch` 与多线程并发 `DB` 写入压测 | 跨列族写入要么全部可见要么全不可见, 列族数据严格隔离且无并发丢失 |
