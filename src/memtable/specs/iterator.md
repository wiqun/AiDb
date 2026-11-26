# memtable: 双向内部迭代器规约

定义 `MemTableIterator` 对 `common::InternalIterator` 的双向遍历, 前缀/精确 `seek` 定位与边界语义. 对应测试见 [iterator-test.md](./iterator-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    Seek["seek(target) / seek_for_prev(target)"] --> Lookup["构造栈上 MemKeyLookup"]
    Lookup --> Bound["SkipMap::lower_bound / upper_bound"]
    Bound -->|命中节点| Cache["更新当前游标 (key, value)"]
    Bound -->|越界| Invalid["游标置 None (valid = false)"]
    Next["next / prev"] --> Step["沿跳表前后指针步进并更新游标"]
```

- **独立 `'static` 生命周期**: `MemTableIterator` 持有 `Arc<SkipMap<MemKey, Bytes>>`, 不借用 `&MemTable` 栈生命期, 可安全嵌入上层 `SuperVersion` 与 `DBIterator`.
- **零堆分配 `seek`**: `seek` 与 `seek_for_prev` 通过 `MemKeyLookup` 直接定位跳表节点; 若传入短于 `8B` 的目标切片, 自动按 `(target, trailer = 0)` 作为 `user_key` 起始边界安全定位.

## 2. 接口定义与行为约定

```rust
pub struct MemTableIterator { /* Arc<SkipMap<MemKey, Bytes>> + current cursor */ }

impl InternalIterator for MemTableIterator {
    fn valid(&self) -> bool;
    fn seek_to_first(&mut self);
    fn seek_to_last(&mut self);
    fn seek(&mut self, target: &[u8]);
    fn seek_for_prev(&mut self, target: &[u8]);
    fn next(&mut self);
    fn prev(&mut self);
    fn key(&self) -> &[u8];
    fn value(&self) -> &[u8];
    fn status(&self) -> Result<()>;
}
```

- **越界与安全访问**:
  - 未定位 (`seek` 前) 或已越界时 `valid() == false`, 此时调用 `key()` 与 `value()` 返回空切片 `&[]`, 严禁 `panic!`;
  - 在 `valid() == false` 状态下调用 `next()` 或 `prev()` 保持无效游标为空操作;
  - `seek(target)` 定位至第一个 `>= target` 的 `InternalKey`; `seek_for_prev(target)` 定位至最后一个 `<= target` 的 `InternalKey`;
  - `status()` 恒返回 `Ok(())`.
