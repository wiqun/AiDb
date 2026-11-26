# memtable: 并发内存表, 冻结与多版本点查 测试说明

本文件对应 [memtable-and-lookup.md](./memtable-and-lookup.md), 说明 `MemKey`, `MemTable` 与 `ImmutableMemTable` 的单元测试及并发压测场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/memtable/mem_key.rs` 与 `src/memtable/table.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test memtable::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] `MemKey` 零分配排序一致性** | 对比 `MemKey` / `MemKeyLookup` 比较序与 `common::compare_internal_key` | 在不同 `user_key`, 同键多 `seq` 与不同 `ValueType` 下排序结果 100% 一致 |
| **[单元测试] 多版本点查与 `max_seq` 快照遮蔽** | 对同一键依次写入 `Put@10`, `Put@20`, `Delete@30`, 分别以 `max_seq = 5, 10, 25, 30` 查询 | 分别精确返回 `NotFound`, `Value(10)`, `Value(20)`, `Deleted` |
| **[单元测试] `Merge` 链与 `RangeTombstone` 全部 6 态** | 构造纯 `Merge` 链, `Put + Merge` 链, `Delete + Merge` 链, 以及 `RangeTombstone` 覆盖旧 `Put`/旧 `Merge`/被更新 `Put`/`Merge` 穿透 | 精确返回对应 6 种 `MemLookup` 变体, 且 `operands` 严格按写入时间从旧到新排列 |
| **[单元测试] 冻结零拷贝与写拒绝对照** | 写入数据与多条重叠 `RangeTombstone` 后调用 `freeze()`, 再尝试写入原 `MemTable` | 冻结后原 `MemTable` 写入返回 `Err(Error::InvalidState(_))`; `ImmutableMemTable` 完整可读且返回编译后的 `FragmentedRangeTombstones` |
| **[组件测试] 多线程并发读写与统计守恒** | `8` 线程并发写入 `Put`/`Delete`/`Merge`/`DeleteRange` 并交错点查 | 无数据竞争与丢失, `stats().entry_count` 与 `min_seq`/`max_seq` 精确吻合 |
