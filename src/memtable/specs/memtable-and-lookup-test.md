# memtable: 并发内存表, 冻结与多版本点查 测试说明

本文件对应 [memtable-and-lookup.md](./memtable-and-lookup.md), 说明有序键排序, `MemTable` 与 `ImmutableMemTable` 的组件白盒测试及并发压测场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/memtable/mem_key.rs`, `src/memtable/bloom.rs` 与 `src/memtable/table.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test memtable::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 内部有序键零分配排序一致性` | 对比内部有序键与栈上查询视图的比较序及 `common::compare_internal_key` | 在不同 `user_key`, 同键多 `seq` 与不同 `ValueType` 下排序结果 100% 一致 |
| `[W] 多版本点查与 `max_seq` 快照遮蔽` | 对同一键依次写入 `Put@10`, `Put@20`, `Delete@30`, 分别以 `max_seq = 5, 10, 25, 30` 查询 | 分别精确返回 `NotFound`, `Value(10)`, `Value(20)`, `Deleted` |
| `[W] `Merge` 链与 `RangeTombstone` 全部 6 态` | 构造纯 `Merge` 链, `Put + Merge` 链, `Delete + Merge` 链, 以及 `RangeTombstone` 覆盖旧 `Put`/旧 `Merge`/被更新 `Put`/`Merge` 穿透 | 精确返回对应 6 种 `MemLookup` 变体, 且 `operands` 严格按写入时间从旧到新排列 |
| `[W] 冻结零拷贝与写拒绝对照` | 写入数据与多条重叠 `RangeTombstone` 后调用 `freeze()`, 再尝试写入原 `MemTable` | 冻结后原 `MemTable` 写入返回 `Err(Error::InvalidState(_))`; `ImmutableMemTable` 完整可读且返回编译后的 `FragmentedRangeTombstones` |
| `[W] 多线程并发读写与统计守恒` | `8` 线程并发写入 `Put`/`Delete`/`Merge`/`DeleteRange` 并交错点查 | 无数据竞争与丢失, `stats().entry_count` 与 `min_seq`/`max_seq` 精确吻合 |
| `[W] Whole-Key Bloom 无假阴性, 低假阳性与空/冲突边界` | 启用 `memtable_bloom_ratio` 写入 `8000` 键后查询全部已写键与 `8000` 缺失键; 另测空 Bloom 与单字冲突键 | 所有已写键零假阴性; 缺失键假阳性率 `< 5%`; 空 Bloom 拒绝全部缺失键; 冲突键插入后均不产生假阴性 |
| `[W] Bloom 删除/范围墓碑/合并/冻结/并发写与内存账本` | 启用 Bloom 执行 `Put`, `Delete`, `Merge`, `DeleteRange`, `freeze()` 及 `8` 线程并发写入, 对比 `bloom_memory_bytes`/`approximate_memory_usage` | `Deleted`/`MergePartial`/范围墓碑覆盖语义不变, 冻结视图共享位图且内存账本包含 Bloom, 默认 `ratio = 0.0` 零 Bloom 分配 |
| `[W] WAL 重放与冻结轮转保持 Bloom 语义` `[Regression]` | `DB` 启用 `memtable_bloom_ratio = 0.05` 写入/删除并 Flush 后再写, 关闭重开触发 WAL 重放, 并核对 `WriteBufferManager` 账本 | 重放与冻结后全部键值/删除结果一致, 活跃表字节包含 Bloom, Flush 后全局账本归零 |
