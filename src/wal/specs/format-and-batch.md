# wal: 批级逻辑载荷与编码格式规约

定义 `WAL` 的 Batch 级单 `BatchRecord` 逻辑编码格式, 零拷贝借用视图与边界校验不变量. 对应测试见 [format-and-batch-test.md](./format-and-batch-test.md).

## 1. 核心流程与机制

```mermaid
flowchart LR
    WB["WriteBatch / WriteGroup"] --> Encode["BatchRecord::encode_into / encode_batch_refs / encode_op_bytes_mut"]
    Encode --> Frame["common::LogFrameWriter (32 KiB CRC32C 物理帧)"]
    Frame --> Reader["common::LogFrameReader"]
    Reader -->|Record| Decode["BatchRecord::decode"]
    Decode -->|尾字节残留或越界| Err["Error::Corruption"]
```

- **批级原子封装**: 单个 `WriteBatch` 或 Group Commit 合并后的 `WriteGroup` 整体编码为一条逻辑 `BatchRecord`, 复用 `common::LogFrameWriter` / `LogFrameReader` 的 `32 KiB` 分块 CRC32C 物理帧持久化; 单条逻辑 Record 落盘失败或尾部截断即整批回滚.
- **键值长度编码**: `cf_id`, `key_len` 与 `val_len` 均采用 LEB128 `Varint` (`u32`) 编码, 单键/单值支持上限至 `u32::MAX` (超限返回 `Error::InvalidArgument`, 严禁静默截断).

## 2. 精确字节布局与字段定义

### `BatchRecord` 逻辑载荷布局

```text
BatchRecord = [first_seq: u64 LE (8B)][op_count: u32 LE (4B)][entry_0 ... entry_{op_count-1}]
entry       = [op_tag: u8 (1B)][cf_id: varint32][key_len: varint32][key][optional val_len: varint32 + val]
```

### 操作类型标签

| 枚举变体 (`BatchOpTag`) | 编码值 | 携带载荷 | 说明 |
| :--- | :---: | :--- | :--- |
| `Put` | `0` | `key` + `value` | 写入或覆盖键值对 |
| `Delete` | `1` | `key` | 点删除墓碑 |
| `Merge` | `2` | `key` + `operand` | `MergeOperator` 增量操作数 |
| `DeleteRange` | `3` | `start_key` + `end_key` | 半开区间 `[start_key, end_key)` 范围墓碑 |

## 3. 接口定义与行为约定

```rust
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOpTag {
    Put = 0,
    Delete = 1,
    Merge = 2,
    DeleteRange = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOp {
    Put { cf_id: u32, key: Bytes, value: Bytes },
    Delete { cf_id: u32, key: Bytes },
    Merge { cf_id: u32, key: Bytes, operand: Bytes },
    DeleteRange { cf_id: u32, start: Bytes, end: Bytes },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOpRef<'a> {
    Put { cf_id: u32, key: &'a [u8], value: &'a [u8] },
    Delete { cf_id: u32, key: &'a [u8] },
    Merge { cf_id: u32, key: &'a [u8], operand: &'a [u8] },
    DeleteRange { cf_id: u32, start: &'a [u8], end: &'a [u8] },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRecord {
    pub first_seq: SequenceNumber,
    pub ops: Vec<BatchOp>,
}

impl BatchRecord {
    pub fn encode_into(&self, buf: &mut Vec<u8>) -> Result<()>;
    pub fn decode(data: &[u8]) -> Result<Self>;
}

pub fn encode_batch_refs(
    first_seq: SequenceNumber,
    ops: &[BatchOpRef<'_>],
    buf: &mut Vec<u8>,
) -> Result<()>;

pub fn encode_batch_header(first_seq: SequenceNumber, op_count: usize) -> Result<[u8; 12]>;

pub fn encode_op_into(op: &BatchOpRef<'_>, buf: &mut Vec<u8>) -> Result<()>;

pub fn checked_u32_len(len: usize, label: &str) -> Result<u32>;

pub fn encode_op_bytes_mut(
    tag: BatchOpTag,
    cf_id: u32,
    a: &[u8],
    b: Option<&[u8]>,
    buf: &mut BytesMut,
) -> Result<(usize, usize, usize, usize)>;
```

- **校验不变量**:
  - `ops.is_empty()` (`op_count == 0`) 时编码返回 `Error::InvalidArgument`, 解码返回 `Error::Corruption`;
  - `first_seq` 必须 `>= 1`, 且 `last_seq = first_seq + op_count - 1 < SEQUENCE_LIMIT`, 越界在编码时返回 `Error::InvalidState`, 解码时返回 `Error::Corruption`;
  - 键或值长度超过 `u32::MAX` 时编码返回 `Error::InvalidArgument`, 严禁静默截断;
  - 解码完成 `op_count` 条目后若仍有未消耗尾字节, 返回 `Error::Corruption`.
