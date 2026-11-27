# common: 键编码, 范围墓碑与 32 KiB 物理帧规约

定义全仓共用的有序键编码, 变长整数, 校验和, 内存范围墓碑切分结构以及供 `wal` 与 `manifest` 复用的 `32 KiB` 物理帧编解码器. 对应测试见 [encoding-and-keys-test.md](./encoding-and-keys-test.md).

## 1. 核心机制

```mermaid
flowchart LR
    Payload["逻辑载荷 Vec/Slice"] --> Writer["LogFrameWriter (32 KiB 分块)"]
    Writer -->|"<= 剩余空间"| Full["Full 单片 (7B 头)"]
    Writer -->|"> 剩余空间"| Frag["First -> Middle* -> Last"]
    Reader["LogFrameReader"] -->|"中间坏块/乱序"| Corrupt["Error::Corruption"]
    Reader -->|"EOF 半截/零尾"| Tail["TruncatedTail (valid_offset)"]
```

- **物理帧流边界**: 每个 `32 KiB` (`32768` 字节) 物理块内可容纳多条 `LogRecord`; 当块尾剩余不足 `7` 字节 (头部大小) 时, 写入 `0x00` 填充至块尾对齐, 下一条记录从新块起始写入.
- **损坏与截断区分**: 只有到达物理 EOF 时遇到的半截头部, 未闭合分片或连续 `0x00` 预分配尾块判定为 `TruncatedTail { valid_offset }`; 文件中间任意偏移出现 CRC32C 不匹配, 长度越界当前块剩余空间, 非法 `RecordType` 或乱序分片一律返回 `Error::Corruption`.

## 2. 数据结构与字节布局

### `SequenceNumber` 与 `ValueType`

- `SequenceNumber` (`pub type SequenceNumber = u64`): `SEQUENCE_LIMIT = 1 << 56`, `MAX_SEQUENCE = (1 << 56) - 1`. `0` 保留给空库水位与待挂载 `ExternalSst`, 合法写入范围 `[1, 2^56)`.
- `ValueType` (`#[repr(u8)]`): `Put = 0`, `Delete = 1`, `Merge = 2`, `RangeDelete = 3`; 查找常量 `K_TYPE_SEEK: u8 = 0`.

### `InternalKey` 字节布局

```text
+--------------------+-------------------------+----------------+
| user_key (N bytes) | !(seq << 8)[0..7] (7B)  | value_type (1B)|
+--------------------+-------------------------+----------------+
```

- **排序语义 (`compare_internal_key`)**: 按 `user_key` 字节字典序**升序** -> `sequence` **降序** -> `value_type` **升序**. 相同 `user_key` 下最新版本排在最前.
- **校验约束**: 解码或构造时校验 `encoded.len() >= 8`, `sequence < SEQUENCE_LIMIT`, 以及合法 `ValueType`, 违者返回 `Error::Corruption` 或 `Error::InvalidState`.

### `Varint` 与 `CRC32C`

- `Varint`: 标准 LEB128 无符号编码, `u32` 最多 `5` 字节, `u64` 最多 `10` 字节; 解码遇到缓冲区提前结束或移位溢出时返回 `Error::Corruption`.
- `CRC32C`: 采用 Castagnoli 多项式硬件加速计算 (`crc32c`), 并提供 RocksDB 兼容掩码函数 `mask_crc(crc)` 与 `unmask_crc(masked)`:
  - `mask_crc(crc) = ((crc >> 15) | (crc << 17)).wrapping_add(0xa282_ead8)`
  - `unmask_crc(masked) = { let rot = masked.wrapping_sub(0xa282_ead8); (rot >> 17) | (rot << 15) }`

### `RangeTombstone` 与 `FragmentedRangeTombstones`

| 结构 | 字段 | 说明与不变量 |
| :--- | :--- | :--- |
| `RangeTombstone` | `start: Bytes`, `end: Bytes`, `sequence: SequenceNumber` | 表示半开区间 `[start, end)` 删除墓碑; `start >= end` 视为无效空区间忽略 |
| `TombstoneFragment` | `start: Bytes`, `end: Bytes`, `seqs: Vec<SequenceNumber>` | 互不重叠的规范化连续片段, 按 `start` 升序排列, 内部 `seqs` 严格降序无重复 |
| `FragmentedRangeTombstones` | `fragments: Vec<TombstoneFragment>` | 通过扫描线将重叠 `RangeTombstone` 切分为互不重叠片段, 支持 O(log F) 二分点查 |

### `32 KiB` `LogRecord` 物理帧头部

```text
+----------------------+------------------+-----------------+-------------------+
| masked_crc32c (4B LE)| length (2B LE)   | record_type (1B)| payload (length B)|
+----------------------+------------------+-----------------+-------------------+
```

- `LOG_BLOCK_SIZE: usize = 32_768`, `LOG_HEADER_SIZE: usize = 7`.
- `RecordType` (`#[repr(u8)]`): `Zero = 0` (预分配零填充), `Full = 1`, `First = 2`, `Middle = 3`, `Last = 4`.
- `masked_crc32c` 覆盖 `[record_type (1B) || payload (length B)]` 经 `mask_crc` 编码.

## 3. 接口定义与行为约定

```rust
pub trait LogSink {
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
}

pub trait LogSource {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

pub fn check_sequence(seq: SequenceNumber) -> Result<()>;
pub fn encode_internal_key(user_key: &[u8], seq: SequenceNumber, value_type: ValueType) -> Vec<u8>;
pub fn encode_internal_key_buffered<F, R>(user_key: &[u8], seq: SequenceNumber, value_type: ValueType, f: F) -> R
where
    F: FnOnce(&[u8]) -> R;
pub fn compare_internal_key(a: &[u8], b: &[u8]) -> std::cmp::Ordering;

pub enum ReadFrameOutcome {
    Record(Vec<u8>),
    Eof,
    TruncatedTail { valid_offset: u64 },
}

pub struct LogFrameWriter<W: LogSink> { /* 追踪块内偏移 */ }
impl<W: LogSink> LogFrameWriter<W> {
    pub fn new(writer: W) -> Self;
    pub fn with_offset(writer: W, initial_offset: u64) -> Self;
    pub fn add_record(&mut self, payload: &[u8]) -> Result<usize>;
    pub fn block_offset(&self) -> usize;
    pub fn total_bytes_written(&self) -> u64;
    pub fn inner(&self) -> &W;
    pub fn inner_mut(&mut self) -> &mut W;
    pub fn into_inner(self) -> W;
}

pub struct LogFrameReader<R: LogSource> { /* 流式重组缓冲区 */ }
impl<R: LogSource> LogFrameReader<R> {
    pub fn new(reader: R) -> Self;
    pub fn read_record(&mut self) -> Result<ReadFrameOutcome>;
    pub fn inner(&self) -> &R;
    pub fn inner_mut(&mut self) -> &mut R;
    pub fn into_inner(self) -> R;
}
```

- **零适配桥接**: `LogSink` 默认实现覆盖 `Vec<u8>`, `&mut Vec<u8>`, `Box<dyn WritableFile>` 与 `&mut dyn WritableFile`; `LogSource` 默认实现覆盖 `&[u8]`, `Box<dyn SequentialFile>` 与 `&mut dyn SequentialFile`, 使 `wal` 与 `manifest` 无需额外包装即可直连 `FileSystem` 句柄并无损透传 `common::Error`.
- **输入与输出**: `encode_internal_key_buffered` 在 `user_key.len() + 8 <= 256` 时使用栈缓冲区零堆分配; `LogFrameWriter::add_record` 支持空切片载荷 (`Full` 帧, `length = 0`) 与任意长度大载荷自动跨块分片, 并合并帧头与载荷为单次 `LogSink::write_all` 系统调用 (`<= 4 KiB` 使用栈缓冲, 其余复用内部 `scratch`), 返回本次实际写入物理字节数 (含头部与块尾补零).
- **边界与异常处理**: `LogFrameReader` 仅在读取到物理 EOF 且存在未闭合分片或尾部零块时返回 `TruncatedTail { valid_offset }`, 供上层据此执行 `truncate(valid_offset)` 自愈; 其余所有非 EOF 位置异常一律返回 `Error::Corruption`.
