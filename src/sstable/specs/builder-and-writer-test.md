# sstable: 构建与外部文件生成 测试说明

本文件对应 [builder-and-writer.md](./builder-and-writer.md), 说明 `SSTableBuilder`, `BlockBuilder` 缓冲复用, `RangeTombstone` 边界扩张及 `SstFileWriter` 外部文件生成的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/sstable/{block_builder,builder}.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test sstable::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `SSTableBuilder` 严格递增键序校验` | 写入乱序或重复 `InternalKey`, 以及同 `user_key` 序列号降序条目 | 乱序或重复键返回 `Error::InvalidArgument`; 同键 `seq` 降序允许通过 |
| `[W] 构建器状态机保护与空表落盘` | 对空表直接 `finish()`, 或在 `abandon()` / `finish()` 后继续调用 `add` | 空表生成仅含元数据的合法 SST; 非 `Building` 状态操作返回 `Error::InvalidState` |
| `[W] 数据块构造器缓冲复用与索引隔离` | 连续构建普通块, 超 `253` restarts 大块与后续普通块 | `BlockBuilder` 重置复用内部缓冲后, 块内 Hash Index 与键值数据无串染 |
| `[W] `RangeTombstone` 边界扩张` | 点键仅覆盖 `"m".."n"`, 添加覆盖 `"a".."z"` 的 `RangeTombstone` | `smallest_key` / `largest_key` 扩张至 `"a"` / `"z"`, `num_range_deletions == 1` |
| `[W] `SstFileWriter` 外部 `seq = 0` 文件生成` | 写入跨多 `DataBlock` 的 `put`/`delete` 与乱序键测试, 并以 `global_seqno = 42` 读取 | 乱序键返回 `InvalidArgument`; 文件原始序列号均为 `0`, 指定 `global_seqno` 透明映射为 `42` |
| `[W] `FaultFs` 落盘 `sync_all` 错误传播` | 通过 `FaultFs` 在 `finish()` 阶段注入 `sync_all` I/O 失败 | `SSTableBuilder::finish` 准确返回 `Error::Io` 而不是静默成功 |
