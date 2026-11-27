# SSTable 构建与外部文件生成白盒测试计划

针对 [builder-and-writer.md](./builder-and-writer.md) 的构建状态机, 键序检查, 范围墓碑边界扩张, 落盘刷写及外部 `seq = 0` SST 生成建立白盒验证.

## 1. SSTableBuilder 键序与状态机测试

- `builder_rejects_out_of_order_or_duplicate_keys`: 写入 `("b", seq=10)` 后再写入 `("a", seq=10)` 或相同的 `("b", seq=10)` 必须返回 `Error::InvalidArgument`; 写入同一 `user_key` 但更高序列号 `("b", seq=11)` 后再写 `("b", seq=9)` 允许通过 (因为 `InternalKey` 按 user_key 升序, seq 降序排列).
- `builder_state_machine_guards`: `abandon()` 或 `finish()` 后再调用 `add` 不应成功 (`finish` 消耗 `self`, `abandon` 后若保留引用或内部校验需保证状态安全). 空表调用 `finish()` 可正常生成仅含 Properties/MetaIndex/Index/Footer 的合法 SST 文件.
- `block_builder_reset_reuses_buffers_and_preserves_hash_index`: 连续构建普通块, 超 `253` restarts 大块与后续普通块, 验证 `BlockBuilder::reset()` 复用内部缓冲且 Hash Index 与键值无串染.

## 2. 区间墓碑边界扩张与统计指标测试

- `builder_range_tombstone_expands_key_bounds`: 仅写入点键 `"m"`..`"n"`, 再添加一个覆盖 `"a"`..`"z"` 的 `RangeTombstone`, 验证 `SstBuildOutput.smallest_key` 的 `user_key` 扩张为 `"a"`, `largest_key` 的 `user_key` 扩张为 `"z"`, 且 `properties.num_range_deletions == 1`.

## 3. SstFileWriter 外部文件生成测试

- `sst_file_writer_generates_seq_zero_sst`: 使用 `SstFileWriter` 写入多条 `put` 与 `delete` (涵盖跨多 `DataBlock`), 验证 `user_key` 乱序输入返回 `Error::InvalidArgument`, `finish()` 后生成的文件可被 `SSTableReader` 打开, 且所有条目的原始序列号均为 `0`, 指定 `global_seqno = 42` 时读取端透明返回 `seq = 42`.
- `builder_propagates_fault_fs_sync_error`: 通过 `FaultFs` 注入 `sync_all` 失败, 验证 `SSTableBuilder::finish` 准确返回 `Error::Io` 而不是静默成功.
