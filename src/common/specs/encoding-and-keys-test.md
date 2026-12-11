# common: 键编码, 范围墓碑与 32 KiB 物理帧 测试说明

本文件对应 [encoding-and-keys.md](./encoding-and-keys.md), 说明键编码, 校验和, 范围墓碑切分与 32 KiB 物理帧编解码器的组件白盒测试场景.

## 1. 测试代码位置与运行命令

- **代码位置**: `src/common/key.rs`, `src/common/codec.rs`, `src/common/range_tombstone.rs`, `src/common/log_frame.rs` 底部 `#[cfg(test)] mod tests` 及 `src/common/log_frame_tests.rs`.
- **按需执行命令**:

```sh
cargo test common::
```

## 2. 测试场景清单

| 场景名称 | 测试输入与前置条件 | 预期结果 |
| :--- | :--- | :--- |
| `[W] `InternalKey` 编码与排序` | 同 `user_key` 不同 `seq` 与 `ValueType`, 不同 `user_key`, 以及栈缓冲与堆分配路径对比 | `user_key` 升序 -> `seq` 降序 -> `ValueType` 升序; `encode_internal_key_buffered` 与 `encode_internal_key` 字节完全一致 |
| `[W] `SequenceNumber` 越界拦截` | `seq = 1 << 56` 调用 `check_sequence` 或解码 | 返回 `Err(Error::InvalidState(_))` |
| `[W] `Varint` 与 `CRC32C` 往返及异常` | `0`, `127`, `128`, `u32::MAX`, `u64::MAX`, 截断字节流, 超长 11B 溢出流; `mask_crc`/`unmask_crc` | 合法值往返一致; 截断或溢出返回 `Err(Error::Corruption(_))` |
| `[W] `FragmentedRangeTombstones` 切分` | 构造多重重叠区间 `[a, d)@10`, `[b, f)@20`, `[c, e)@5`, 空区间 `[z, a)@30`, 并在不同 `max_seq` 下点查边界键 `a`, `b`, `d`, `f` | 片段互不重叠且 `seqs` 降序; `max_covering_seq` 遵循半开区间语义并被 `max_seq` 正确过滤 |
| `[W] `LogFrame` 跨块与块尾补零` | 连续写入使块尾剩余 `0..6` 字节后再写新记录, 写入跨越 `3` 个 `32 KiB` 块的超大载荷 (`> 70 KiB`) 与空载荷 `b""` | `LogFrameReader` 完整还原每条载荷, `TruncatedTail` 未误触发 |
| `[W] `LogFrame` 尾部截断 vs 中间坏块` | 1) 在文件物理尾部截断半截头部, 截断在 `First` 之后或追加全零预分配块; 2) 在文件中间位置翻转 CRC 比特, 写入孤立 `Middle`/`Last` 或伪造越界 `length` | 场景 1) 返回 `Ok(ReadFrameOutcome::TruncatedTail { valid_offset })` 且 `valid_offset` 精确指向最后完整记录末尾; 场景 2) 立即返回 `Err(Error::Corruption(_))` |
