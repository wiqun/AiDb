# SuperVersion 与读路径白盒测试计划

针对 [superversion-and-read-path.md](./superversion-and-read-path.md) 的多版本点查, 跨层 `MergeOperator`, `DeleteRange` 掩盖, `Snapshot` 隔离与双向 `DBIterator` 建立端到端白盒验证.

## 1. 点查语义与批量读测试

- `db_crud_get_pinned_multi_get_and_key_exists`: 验证 `put`, `get`, `get_pinned`, `multi_get`, `key_exists` 与 `delete` 基本行为; 验证 `multi_get` 返回切片与单键一致性.

## 2. 跨层 MergeOperator 与 DeleteRange 测试

- `db_merge_operator_across_memtable_sst_and_compaction`: 构造同时跨越 `active_mem`, `imm_mem`, `L0` 与 `L1` 的多条 `Merge` 操作数与基底 `Put`, 验证在 Flush 前, Flush 后及 Compaction 后点查与扫描均按从旧到新准确折叠.
- `db_delete_range_memtable_sst_and_iterator`: 验证活跃 `MemTable` 内未落盘的 `delete_range`, 落盘后 SST 内的 `delete_range` 对点查 (`get`) 与双向 `DBIterator` 均准确屏蔽被覆盖区间并保留区间外与更新序列号的新值.

## 3. Snapshot 隔离与双向 DBIterator 边界测试

- `db_snapshot_isolation_and_bidirectional_iterator_bounds`: 创建 `Snapshot` 后继续写入/删除/覆盖范围, 验证快照 `get` 与 `iter` 严格隔离后续变更; 验证 `DBIterator` 的 `seek_to_first`, `seek_to_last`, `seek`, `seek_for_prev`, `next`, `prev` 及 `iterate_lower_bound` / `iterate_upper_bound` 边界截断.

## 4. 缺陷回归测试

- `[Regression]` `regression_bug_04_iterator_pins_obsolete_sst_until_drop` (`src/db/regression_tests.rs`): 持有旧 `DBIterator` 期间触发 Compaction 与 `gc_obsolete_files`, 验证旧 SST 在迭代器释放前不被物理删除且可继续遍历, 释放后由 `Drop` 补扫清理.
- `[Regression]` `regression_bug_04_guard_and_drop_cf_pin_obsolete_sst` (`src/db/regression_tests.rs`): 验证 `FileDeletionGuard` (`disable_file_deletions`) 窗口与 `drop_column_family` 安装空 `Version` 后旧 SST 均受 `SuperVersion` 保护并在释放后回收.
