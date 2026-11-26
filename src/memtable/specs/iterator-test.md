# memtable: 双向内部迭代器 测试说明

本文件对应 [iterator.md](./iterator.md), 说明 `MemTableIterator` 的双向迭代与定位单元测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/memtable/iterator.rs` 底部 `#[cfg(test)] mod tests`.
- **按需执行命令**:

```sh
cargo test memtable::
```

## 2. 测试场景清单

| 类别 / 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| **[单元测试] 空表与未定位安全边界** | 对空 `MemTable` 调用 `seek_to_first`, `seek_to_last`, `seek`, `seek_for_prev`, `next`, `prev`, `key`, `value` | `valid()` 恒为 `false`, `key()`/`value()` 返回 `&[]`, `status().is_ok()`, 无任何 panic |
| **[单元测试] 正向与反向全量遍历互逆** | 写入多键与同键多版本后分别执行 `seek_to_first -> next*` 与 `seek_to_last -> prev*` | 正向按 `InternalKey` 严格升序 (同 `user_key` 序列号降序), 反向严格为正向逆序 |
| **[单元测试] `seek` 与 `seek_for_prev` 精准/间隙/越界** | 分别传入精确存在的 `InternalKey`, 落在两键之间的中间值, 小于最小键与大于最大键的目标, 以及 `< 8B` 的纯 `user_key` | `seek` 定位至首个 `>= target` 节点; `seek_for_prev` 定位至最后 `<= target` 节点; 越界返回 `valid() == false` |
| **[单元测试] `next` 与 `prev` 交替转向** | 定位到中间节点后连续执行 `next() -> next() -> prev() -> prev()` | 游标在相邻节点间精确往返无错位或漏项 |
