# db: SuperVersion 与读路径 测试说明

本文件对应 [superversion-and-read-path.md](./superversion-and-read-path.md), 说明无锁 `SuperVersion` 点查, 跨层 `MergeOperator`, `DeleteRange` 掩盖, `Snapshot` 隔离, 双向 `DBIterator` 与延迟文件清理的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/db/tests.rs`, `src/db/regression_tests.rs` 与 `src/db/multicf_regression_tests.rs`.
- **按需执行命令**:

```sh
cargo test db::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] 点查全接口 (`get` / `get_pinned` / `multi_get` / `key_exists`)` | 写入并删除多组键值, 分别通过单键, 零拷贝与批量接口查询 | `get`, `get_pinned`, `multi_get` 与 `key_exists` 语义与返回值完全一致 |
| `[W] 跨全层 `MergeOperator` 折叠` | 同 `user_key` 构造跨越活跃 `MemTable`, 不可变 `MemTable`, `L0` 与 `L1` 的 `Merge` 与基底 `Put` | Flush 前, Flush 后与 Compaction 后点查和扫描均按从旧到新精确折叠 |
| `[W] `DeleteRange` 跨层掩盖与边界保留` | 分别在活跃 `MemTable` 与落盘 SST 内写入 `delete_range`, 并插入新序列号写入 | 点查与双向 `DBIterator` 均屏蔽被覆盖区间, 区间外与更新序列号的新值正常可见 |
| `[W] `Snapshot` 隔离与双向迭代边界` | 创建 `Snapshot` 后继续写入/删除/覆盖范围, 结合 `iterate_lower_bound` / `iterate_upper_bound` 正反遍历 | 快照严格隔离后续变更; `seek_to_first`/`seek_to_last`/`seek`/`seek_for_prev`/`next`/`prev` 严格遵守上下界 |
| `[W] 在途迭代器钉住旧 SST` `[Regression]` | 持有旧 `DBIterator` 期间触发 Compaction 与过时文件回收, 遍历后再 `Drop` 迭代器 | 迭代器释放前旧 SST 不被物理删除且可正常遍历; 释放后由 `Drop` 触发延迟补扫回收 |
| `[W] 保护窗口与删列族延迟回收` `[Regression]` | 开启文件删除保护窗口与执行 `drop_column_family` 安装空视图 | 保护窗口与在途 `SuperVersion` 释放前物理 SST 均不被提前删除, 释放后完成回收 |
| `[W] `PrefixBloom` 单前缀剪枝与范围墓碑保留` | 配置 `PrefixExtractor` 写入多个前缀 `L0` SST 与跨区间 `RangeTombstone` 后按前缀区间迭代及 `multi_get_pinned_cf` | 无关前缀文件被 `PrefixBloom` 跳过, 范围墓碑遮蔽生效, 零拷贝 `multi_get_pinned_cf` 返回精确结果 |
