---
status: Accepted
date: 2026-11-26
components: [common, wal, db]
related: [0001-layered-dag-and-public-api, 0002-multi-instance-and-column-family]
supersedes:
superseded_by:
reason:
---

# ADR-0003: WAL 32 KiB 批级单 Record 格式, 流式恢复与多 CF 回收

## 1. 问题与背景

嵌入式 LSM 存储引擎的 WAL 需要同时满足高频多键批写吞吐, 超长键值安全与崩溃后有界内存恢复. 若采用以下常见朴素实现, 在高负载或故障恢复场景下会暴露严重隐患:
1. 逐条写操作独立编码 7B 帧头并依赖额外的 `BatchStart` 哨兵标记批边界, 在高频多 Key 写入下显著放大 WAL 体积与编码 CPU, 且需额外状态机处理半截批;
2. 使用固定窄整型 (`u16`) 编码键长, 遇到超过 `65535 B` 的合法键时存在静默截断风险;
3. 启动恢复时将全部 WAL 条目一次性反序列化物化到内存数组再回放, 或在非严格模式下跳过中间坏块, 大 WAL 重启存在 OOM 风险, 跳过损坏块则会静默丢失已提交数据或破坏序列号连续性.

## 2. 最终决策

采用 **32 KiB 固定分块物理帧 + Batch 级单 Record 逻辑编码 + 流式有界恢复**:

1. **物理帧层 (`common` 复用)**:
   - WAL 按固定 `32 KiB` 物理块切分, 每片携带 7B 头部 `[CRC32C: 4B LE][Length: 2B LE][RecordType: 1B]`, `RecordType` 包括 `Zero=0` (预分配零尾), `Full=1`, `First=2`, `Middle=3`, `Last=4`;
   - `CRC32C` 覆盖 `RecordType + Payload`; 单个逻辑 Record 跨块时自动拆分为 `First -> Middle* -> Last` 分片链. 该无状态编解码器下沉至 `common` 供 `wal` 与 `manifest` 共同复用.
2. **逻辑载荷层 (`BatchRecord`)**:
   - 单个 `WriteBatch` (或 Group Commit 合并后的批) 编码为**一条逻辑 Record**: `[first_seq: u64 LE][op_count: u32 LE][entry_0 ... entry_{n-1}]`;
   - 每条 `entry` 编码为 `[op_tag: u8 (Put/Delete/DeleteRange/Merge)][cf_id: varint32][key_len: varint32][key][optional val_len: varint32 + val]`;
   - 单 Record 天然保证 Batch 级崩溃原子性, 并以 `varint32` 支持变长键, 避免 `BatchStart` 哨兵状态机与 `u16` 键长截断隐患.
3. **流式恢复与完整性红线**:
   - `DB::open` 通过流式迭代器逐批解码并直接写入对应 CF 的 `MemTable`, 避免全量物化内存数组; 若恢复期某 CF `MemTable` 达到 `write_buffer_size`, 允许就地执行 Flush 以严格约束恢复期内存峰值;
   - 仅在**最后一个 WAL 文件的物理尾部**遇到截断/未写完分片或预分配零尾时, 执行物理截断自愈 (`set_len`) 并记录 warn; 任何**非末尾位置的坏块, 非法分片序列或 CRC32C 校验失败**一律立即返回 `Error::Corruption` 中止打开.
4. **多 CF WAL 回收与防钉死**:
   - 每个 CF 在 `Manifest` 持久化记录其已落盘对应的 `log_number`; WAL GC 仅清理编号严格小于 `min(active_cfs.log_number)` 的旧文件;
   - 当未回收 WAL 总字节超过 `max_total_wal_size` 时, 触发钉住最老 WAL 的冷 CF 自动 Flush, 防止旧 WAL 无限堆积.

## 3. 否决的备选方案

- **备选方案 A: 保留单 op 独立 Record + `BatchStart` 哨兵**:
  - **放弃原因**: 单次多 Key 批写产生冗余帧头与状态机分支, 无法从物理格式上天然隔离半截 Batch.
- **备选方案 B: 无固定块边界的连续变长帧**:
  - **放弃原因**: 无法优雅兼容磁盘空间预分配的尾部零填充, 且超大记录缺少分片界定.
- **备选方案 C: 启动恢复全量读入内存或允许跳过中间损坏块**:
  - **放弃原因**: 全量物化在大 WAL 下易 OOM; 跳过中间坏块会静默丢失已提交数据或破坏序列号连续性.

## 4. 影响与妥协代价

- **获得收益**: 批写 WAL 空间与编码开销显著下降, 彻底消除 `u16` 键长截断隐患, 恢复期内存占用有界且数据完整性边界清晰确定.
- **妥协与限制**: 单个超级 `WriteBatch` 在编码时仍需暂存于内存缓冲直至写入物理分片; 跨块分片逻辑相比单帧更复杂, 需在 `wal` 组件白盒契约中重点覆盖跨块, 尾部残损与中间坏块测试.
