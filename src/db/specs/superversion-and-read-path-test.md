# db: SuperVersion 与读路径 测试说明

本文件对应 [superversion-and-read-path.md](./superversion-and-read-path.md), 说明无锁 `SuperVersion` 点查, 跨层 `MergeOperator`, `DeleteRange` 掩盖, `Snapshot` 隔离, 双向 `DBIterator` 与延迟文件清理的白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/db/snapshot.rs`, `src/db/tests.rs`, `src/db/ops_tests.rs`, `src/db/regression_tests.rs`, `src/db/multicf_regression_tests.rs`, `src/db/super_version_tests.rs` 与 `src/db/batch_read_tests.rs`.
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
| `[W] 按 CF 启用 `MemTable` Bloom 的点查与账本` | 打开 `memtable_bloom_ratio = 0.05` 的 CF, 写入/删除/Flush 后再写并重开重放, 核对 `WriteBufferManager` 账本 | 全部键值与删除结果一致, 活跃表字节与可写账本包含 Bloom, Flush 后账本归零 |
| `[W] `SnapshotList` 重复序列/溢出槽位与释放清理` | 同一与不同序列号各持有多份令牌 (含 `0` 序列), 超出 `256` 槽位触发溢出并重复释放 | `active_sequences` 严格升序去重, `active_count` 精确计数; 全部释放后槽位与溢出表归零无泄漏 |
| `[W] 并发快照创建/释放/汇总线性一致` `[Regression]` | 多线程反复 `acquire`/`release` 同一与不同序列号, 并发线程持续 `active_sequences` 与 `active_count` 并持有锚点快照 | 已返回的持有令牌必出现在后续汇总中, 锚点持续可见, 列表有序无重复, 结束后活跃数为 `0` |
| `[W] 并发快照/Flush/Compaction/扫描保活旧版本` `[Regression]` | 持有 `v0`/`v1` 快照期间多线程持续写入并 Flush/Compaction, 另外线程持续创建/释放快照点查 | 两个旧快照始终读到精确旧值, 无提前回收导致丢版本, 全部释放后 `num_snapshots == 0` |
| `[W] 在途迭代器钉住旧 SST` `[Regression]` | 持有旧 `DBIterator` 期间触发 Compaction 与过时文件回收, 遍历后再 `Drop` 迭代器 | 迭代器释放前旧 SST 不被物理删除且可正常遍历; 释放后由 `Drop` 触发延迟补扫回收 |
| `[W] 保护窗口与删列族延迟回收` `[Regression]` | 开启文件删除保护窗口与执行 `drop_column_family` 安装空视图 | 保护窗口与在途 `SuperVersion` 释放前物理 SST 均不被提前删除, 释放后完成回收 |
| `[W] `PrefixBloom` 单前缀剪枝与范围墓碑保留` | 配置 `PrefixExtractor` 写入多个前缀 `L0` SST 与跨区间 `RangeTombstone` 后按前缀区间迭代及 `multi_get_pinned_cf` | 无关前缀文件被 `PrefixBloom` 跳过, 范围墓碑遮蔽生效, 零拷贝 `multi_get_pinned_cf` 返回精确结果 |
| `[W] `multi_get_pinned_cf` 跨 SST 批量缺块合并与 `BlockCache` 复用` | 两个 L0 SST 共 `16` 个大值键, `RecordingFs` 统计 `read_multi_at`, 连续两次调用 `multi_get_pinned_cf` | 首次冷读仅一次文件系统批量提交且携带多个 `ReadSpan`, 返回顺序与值精确; 第二次全部命中 `BlockCache` 且不触发批量读 |
| `[W] 批量 `multi_get` 同块重复键去重` | 单 SST 同数据块内三个小值键, 以重复键序列调用 `multi_get` | 仅一次 `read_multi_at` 请求覆盖该数据块, 重复键返回值与顺序正确 |
| `[W] 批量读部分失败隔离与 `FaultFs` CRC 校验恢复` | 批次中注入单项 `Error::Io`, 以及 `FaultFs::InjectReadCorruption` 翻转目标 SST 数据块首字节后重试 | 部分失败仍回填成功块且仅失败键在重试时缺块读取; 损坏块暴露 `Error::Corruption`, 清除规则后再次批量读取成功且不返回脏缓存 |
| `[W] 批量 `multi_get` 跨层 `Merge`/删除/`DeleteRange`/快照语义` | 配置 `MergeOperator`, 跨 Flush 写入基底与多层 `Merge`, `Delete`, `delete_range`, 重键及快照后覆盖 | `multi_get` 与 `multi_get_pinned_cf` 返回精确折叠结果, 重复键顺序保持; `Snapshot` 仍读取旧版本, 批量读见最新值 |
| `[W] 前向扫描与压实输入批量预读` | `RecordingFs` 记录多块 SST 的 `DBIterator` 前向扫描与手动 `compact_range` 输入扫描 | 两条路径均触发多块 `read_multi_at` (`ra_batch_max_spans >= 2`), 扫描计数与压实后 `multi_get` 数据完整 |
