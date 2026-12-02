---
status: Accepted
date: 2026-12-02
components: [common, cache, sstable, compaction, db]
related: [0004-sstable-storage-format, 0006-superversion-cache-and-group-commit, 0009-adaptive-write-thread-and-nonblocking-write-path]
supersedes:
superseded_by:
reason:
---

# ADR-0010: PrefixBloom, 已解析块视图缓存与无锁多键点查

## 1. 问题与背景

在 `2C / 2G` 高并发读写与短前缀范围扫描负载下, `perf` 实证采样暴露出存储引擎热路径四类显著 CPU 开销:
1. 低核受限环境下 `WriteThread` 默认 `2048` 次自旋与 `250 us` 让出窗口导致 Follower 空转消耗 `10% ~ 15.8%` CPU;
2. `BlockCache` 仅缓存原始 `Bytes`, 每次点查与迭代命中均重跑 `Block::from_bytes` 与 `decode_varint32` 校验解码, 且 64 分片缺少缓存行对齐;
3. 范围扫描即使设置了 `iterate_lower_bound` / `iterate_upper_bound`, 在多 `L0` `SSTable` 覆盖同一大槽位区间时仍须逐文件打开并 `seek`;
4. 宿主层 `WriteBatch` 组装与多键点查被迫拷贝 `Bytes` 或借用全局 `SnapshotList` 互斥锁.

## 2. 最终决策

1. **8B 字级 `BlockedBloom2` 与安全单前缀 `PrefixBloom`**:
   - 新增 `"aidb.BlockedBloom2"` (`BlockedBloom2FilterPolicy`, 8B 字级双哈希 + `u128` `fastrange` 替代取模) 作为新建 `SSTable` 默认过滤策略;
   - `SSTableReader` 按 `SstProperties.filter_policy_name` 自动分发 `"aidb.BlockedBloom"` 与 `"aidb.BlockedBloom2"`, 保证 100% 向后兼容存量 SST 文件, 零假阴性风险;
   - 新增 `SliceTransform` (`PrefixExtractor`) 与 `prefix_filter.<name>` 元块; `DBIterator` 仅当 `[iterate_lower_bound, iterate_upper_bound)` 严格收敛于同一前缀半开区间 `[prefix, prefix_next)` 时才启用 `prefix_may_match` 跳过无关 `SSTable`, 并照常保留 `RangeTombstone` 收集.
2. **已解析 `BlockCache` 视图与 64B 分片对齐**:
   - `BlockCache` 扩展 `get_parsed` / `insert_parsed` 直接缓存 `Arc<Block>`, 64 分片采用 `#[repr(align(64))]` 对齐消除跨核伪共享; 因实测分片互斥锁占比 `< 2%`, 暂不重写 Clock/S3-FIFO 驱逐结构以控制复杂度.
3. **零拷贝 `WriteBatch`, 无锁 `multi_get_pinned_cf` 与 `WriteThread` 收敛**:
   - `WriteBatch` 提供 `*_cf_bytes` 直接接管 `Bytes` 所有权; 新增单次 `SuperVersion + committed_seq` 一致 `multi_get_pinned_cf`; `get_pinned_cf` 延迟直方图改为 `1/64` 采样;
   - `WriteThread` 自旋上限收敛至 `256` 次, 让出上限收敛至 `40 us`, 保留 `yield_credit` 自适应退避.

## 3. 否决的备选方案

- **备选方案 A: 原地修改 `"aidb.BlockedBloom"` 哈希函数而不改策略名**:
  - **放弃原因**: 读取旧版本落盘 `SSTable` 会触发致命假阴性导致静默丢数据.
- **备选方案 B: 本轮将 `BlockCache` 重写为无锁 Clock / S3-FIFO**:
  - **放弃原因**: 实测 `perf` 中 `BlockCache::get_internal` 占比仅 `1.44%`, 重写驱逐状态机收益远低于缓存已解析 `Arc<Block>` 且引入高复杂度.
- **备选方案 C: 仅凭 `iterate_lower_bound` 匹配 `PrefixBloom` 而不校验 `iterate_upper_bound`**:
  - **放弃原因**: 跨前缀开放区间扫描会漏读后续前缀的数据, 违反范围查询正确性.

## 4. 影响与妥协代价

- **获得收益**: 消除 `WriteThread` 2C 空转, `Block` 重复解析与宿主层 `WriteBatch` 二次拷贝, 显著加速多 `L0` 下的同前缀短扫描与多键点查.
- **妥协与限制**: 每个启用 `PrefixExtractor` 的 `SSTable` 会多出一个 `prefix_filter.*` 元块并占用极少量高优缓存; 延迟直方图 `db_op_get` 改为 `1/64` 采样以换取读热路径零 `Instant::now()` 开销.
