//! `WAL` 批级逻辑记录 (`BatchRecord`) 编解码与边界校验.

use bytes::{BufMut, Bytes, BytesMut};

use crate::common::{
    Error, Result, SEQUENCE_LIMIT, SequenceNumber, decode_varint32, encode_varint32,
};

/// 逻辑批操作类型标签.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOpTag {
    Put = 0,
    Delete = 1,
    Merge = 2,
    DeleteRange = 3,
}

impl TryFrom<u8> for BatchOpTag {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Put),
            1 => Ok(Self::Delete),
            2 => Ok(Self::Merge),
            3 => Ok(Self::DeleteRange),
            _ => Err(Error::Corruption(format!("invalid BatchOpTag: {value}"))),
        }
    }
}

/// 持有所有权的 `BatchRecord` 单条操作.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOp {
    Put {
        cf_id: u32,
        key: Bytes,
        value: Bytes,
    },
    Delete {
        cf_id: u32,
        key: Bytes,
    },
    Merge {
        cf_id: u32,
        key: Bytes,
        operand: Bytes,
    },
    DeleteRange {
        cf_id: u32,
        start: Bytes,
        end: Bytes,
    },
}

impl BatchOp {
    pub fn as_ref(&self) -> BatchOpRef<'_> {
        match self {
            Self::Put { cf_id, key, value } => BatchOpRef::Put {
                cf_id: *cf_id,
                key,
                value,
            },
            Self::Delete { cf_id, key } => BatchOpRef::Delete { cf_id: *cf_id, key },
            Self::Merge {
                cf_id,
                key,
                operand,
            } => BatchOpRef::Merge {
                cf_id: *cf_id,
                key,
                operand,
            },
            Self::DeleteRange { cf_id, start, end } => BatchOpRef::DeleteRange {
                cf_id: *cf_id,
                start,
                end,
            },
        }
    }
}

/// 零拷贝借用视图, 供写路径直接编码入缓冲.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOpRef<'a> {
    Put {
        cf_id: u32,
        key: &'a [u8],
        value: &'a [u8],
    },
    Delete {
        cf_id: u32,
        key: &'a [u8],
    },
    Merge {
        cf_id: u32,
        key: &'a [u8],
        operand: &'a [u8],
    },
    DeleteRange {
        cf_id: u32,
        start: &'a [u8],
        end: &'a [u8],
    },
}

/// 单条完整 `WAL` 逻辑批记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRecord {
    pub first_seq: SequenceNumber,
    pub ops: Vec<BatchOp>,
}

impl BatchRecord {
    /// 返回本批最后一条操作的序列号.
    pub fn last_seq(&self) -> SequenceNumber {
        self.first_seq
            .saturating_add(self.ops.len().saturating_sub(1) as u64)
    }

    /// 编码为新建字节向量.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// 编码并追加至目标缓冲区.
    pub fn encode_into(&self, buf: &mut Vec<u8>) -> Result<()> {
        let refs: Vec<BatchOpRef<'_>> = self.ops.iter().map(BatchOp::as_ref).collect();
        encode_batch_refs(self.first_seq, &refs, buf)
    }

    /// 从字节切片完整解码并校验 `BatchRecord`.
    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < 12 {
            return Err(Error::Corruption("BatchRecord header too short".into()));
        }
        let first_seq = u64::from_le_bytes(
            data[..8]
                .try_into()
                .map_err(|_| Error::Corruption("BatchRecord seq slice error".into()))?,
        );
        let op_count = u32::from_le_bytes(
            data[8..12]
                .try_into()
                .map_err(|_| Error::Corruption("BatchRecord count slice error".into()))?,
        );
        validate_batch_bounds(first_seq, op_count as usize, true)?;

        let mut cursor = &data[12..];
        let mut ops = Vec::with_capacity((op_count as usize).min(4096));
        for _ in 0..op_count {
            ops.push(decode_one_op(&mut cursor)?);
        }
        if !cursor.is_empty() {
            return Err(Error::Corruption(format!(
                "BatchRecord has {} trailing bytes",
                cursor.len()
            )));
        }
        Ok(Self { first_seq, ops })
    }
}

/// 将借用操作切片直接编码为 `BatchRecord` 写入 `buf`.
pub fn encode_batch_refs(
    first_seq: SequenceNumber,
    ops: &[BatchOpRef<'_>],
    buf: &mut Vec<u8>,
) -> Result<()> {
    validate_batch_bounds(first_seq, ops.len(), false)?;
    let op_count = u32::try_from(ops.len())
        .map_err(|_| Error::InvalidArgument("BatchRecord op_count exceeds u32::MAX".into()))?;

    buf.extend_from_slice(&first_seq.to_le_bytes());
    buf.extend_from_slice(&op_count.to_le_bytes());
    for op in ops {
        encode_one_op(op, buf)?;
    }
    Ok(())
}

/// 编码 `BatchRecord` 12 字节头部 (`first_seq: u64 LE` + `op_count: u32 LE`).
pub fn encode_batch_header(first_seq: SequenceNumber, op_count: usize) -> Result<[u8; 12]> {
    validate_batch_bounds(first_seq, op_count, false)?;
    let count_u32 = u32::try_from(op_count)
        .map_err(|_| Error::InvalidArgument("BatchRecord op_count exceeds u32::MAX".into()))?;
    let mut hdr = [0u8; 12];
    hdr[..8].copy_from_slice(&first_seq.to_le_bytes());
    hdr[8..12].copy_from_slice(&count_u32.to_le_bytes());
    Ok(hdr)
}

/// 将单条操作直接编码为 `BatchRecord` 线格式写入 `buf`.
pub fn encode_op_into(op: &BatchOpRef<'_>, buf: &mut Vec<u8>) -> Result<()> {
    encode_one_op(op, buf)
}

#[inline]
fn put_varint32(buf: &mut BytesMut, mut v: u32) {
    let mut tmp = [0u8; 5];
    let mut i = 0usize;
    while v >= 0x80 {
        tmp[i] = (v as u8) | 0x80;
        v >>= 7;
        i += 1;
    }
    tmp[i] = v as u8;
    buf.put_slice(&tmp[..=i]);
}

/// 将单条操作按 `BatchRecord` 线格式编码至 `BytesMut`, 返回 `(k_start, k_end, v_start, v_end)`.
#[inline]
pub fn encode_op_bytes_mut(
    tag: BatchOpTag,
    cf_id: u32,
    a: &[u8],
    b: Option<&[u8]>,
    buf: &mut BytesMut,
) -> (usize, usize, usize, usize) {
    buf.put_u8(tag as u8);
    put_varint32(buf, cf_id);
    put_varint32(buf, a.len() as u32);
    let k_start = buf.len();
    buf.put_slice(a);
    let k_end = buf.len();
    if let Some(val) = b {
        put_varint32(buf, val.len() as u32);
        let v_start = buf.len();
        buf.put_slice(val);
        let v_end = buf.len();
        (k_start, k_end, v_start, v_end)
    } else {
        (k_start, k_end, k_end, k_end)
    }
}

/// 将任意借用操作迭代器直接编码为 `BatchRecord` 写入 `buf` (免构造中间切片).
pub fn encode_batch_iter<'a, I>(
    first_seq: SequenceNumber,
    op_count: usize,
    ops: I,
    buf: &mut Vec<u8>,
) -> Result<()>
where
    I: IntoIterator<Item = BatchOpRef<'a>>,
{
    validate_batch_bounds(first_seq, op_count, false)?;
    let count_u32 = u32::try_from(op_count)
        .map_err(|_| Error::InvalidArgument("BatchRecord op_count exceeds u32::MAX".into()))?;

    buf.extend_from_slice(&first_seq.to_le_bytes());
    buf.extend_from_slice(&count_u32.to_le_bytes());
    let mut actual = 0usize;
    for op in ops {
        encode_one_op(&op, buf)?;
        actual += 1;
    }
    if actual != op_count {
        return Err(Error::InvalidState(format!(
            "BatchRecord op_count mismatch: expected {op_count}, encoded {actual}"
        )));
    }
    Ok(())
}

fn validate_batch_bounds(
    first_seq: SequenceNumber,
    op_count: usize,
    is_decode: bool,
) -> Result<()> {
    if op_count == 0 {
        return Err(if is_decode {
            Error::Corruption("BatchRecord op_count must be > 0".into())
        } else {
            Error::InvalidArgument("BatchRecord ops must not be empty".into())
        });
    }
    if first_seq == 0 {
        return Err(if is_decode {
            Error::Corruption("BatchRecord first_seq must be >= 1".into())
        } else {
            Error::InvalidState("BatchRecord first_seq must be >= 1".into())
        });
    }
    let last_seq = first_seq
        .checked_add((op_count - 1) as u64)
        .filter(|&last| last < SEQUENCE_LIMIT);
    if last_seq.is_none() {
        return Err(if is_decode {
            Error::Corruption("BatchRecord sequence overflows 2^56".into())
        } else {
            Error::InvalidState("BatchRecord sequence overflows 2^56".into())
        });
    }
    Ok(())
}

fn encode_one_op(op: &BatchOpRef<'_>, buf: &mut Vec<u8>) -> Result<()> {
    match *op {
        BatchOpRef::Put { cf_id, key, value } => {
            buf.push(BatchOpTag::Put as u8);
            encode_varint32(buf, cf_id);
            write_len_prefixed(buf, key)?;
            write_len_prefixed(buf, value)?;
        }
        BatchOpRef::Delete { cf_id, key } => {
            buf.push(BatchOpTag::Delete as u8);
            encode_varint32(buf, cf_id);
            write_len_prefixed(buf, key)?;
        }
        BatchOpRef::Merge {
            cf_id,
            key,
            operand,
        } => {
            buf.push(BatchOpTag::Merge as u8);
            encode_varint32(buf, cf_id);
            write_len_prefixed(buf, key)?;
            write_len_prefixed(buf, operand)?;
        }
        BatchOpRef::DeleteRange { cf_id, start, end } => {
            buf.push(BatchOpTag::DeleteRange as u8);
            encode_varint32(buf, cf_id);
            write_len_prefixed(buf, start)?;
            write_len_prefixed(buf, end)?;
        }
    }
    Ok(())
}

fn write_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| Error::InvalidArgument("BatchOp slice exceeds u32::MAX".into()))?;
    encode_varint32(buf, len);
    buf.extend_from_slice(bytes);
    Ok(())
}

fn decode_one_op(cursor: &mut &[u8]) -> Result<BatchOp> {
    let Some((&raw_tag, rest)) = cursor.split_first() else {
        return Err(Error::Corruption("truncated BatchOp tag".into()));
    };
    *cursor = rest;
    let tag = BatchOpTag::try_from(raw_tag)?;
    let cf_id = read_varint32(cursor)?;
    let key = read_len_prefixed(cursor)?;

    match tag {
        BatchOpTag::Put => Ok(BatchOp::Put {
            cf_id,
            key,
            value: read_len_prefixed(cursor)?,
        }),
        BatchOpTag::Delete => Ok(BatchOp::Delete { cf_id, key }),
        BatchOpTag::Merge => Ok(BatchOp::Merge {
            cf_id,
            key,
            operand: read_len_prefixed(cursor)?,
        }),
        BatchOpTag::DeleteRange => Ok(BatchOp::DeleteRange {
            cf_id,
            start: key,
            end: read_len_prefixed(cursor)?,
        }),
    }
}

fn read_varint32(cursor: &mut &[u8]) -> Result<u32> {
    let (val, used) = decode_varint32(cursor)?;
    *cursor = &cursor[used..];
    Ok(val)
}

fn read_len_prefixed(cursor: &mut &[u8]) -> Result<Bytes> {
    let len = read_varint32(cursor)? as usize;
    if cursor.len() < len {
        return Err(Error::Corruption("truncated BatchOp slice payload".into()));
    }
    let slice = Bytes::copy_from_slice(&cursor[..len]);
    *cursor = &cursor[len..];
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_roundtrip_all_ops_and_refs_equivalence() {
        let record = BatchRecord {
            first_seq: 100,
            ops: vec![
                BatchOp::Put {
                    cf_id: 0,
                    key: Bytes::from_static(b"k1"),
                    value: Bytes::from_static(b"v1"),
                },
                BatchOp::Delete {
                    cf_id: 2,
                    key: Bytes::from_static(b"k2"),
                },
                BatchOp::Merge {
                    cf_id: 1,
                    key: Bytes::from_static(b"k3"),
                    operand: Bytes::from_static(b"+5"),
                },
                BatchOp::DeleteRange {
                    cf_id: 3,
                    start: Bytes::from_static(b"a"),
                    end: Bytes::from_static(b"z"),
                },
            ],
        };
        assert_eq!(record.last_seq(), 103);

        let encoded = record.encode().unwrap();
        let mut ref_buf = Vec::new();
        let refs: Vec<BatchOpRef<'_>> = record.ops.iter().map(BatchOp::as_ref).collect();
        encode_batch_refs(100, &refs, &mut ref_buf).unwrap();
        assert_eq!(encoded, ref_buf);

        let decoded = BatchRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, record);
    }

    #[test]
    fn batch_supports_keys_and_values_over_65535_bytes() {
        let big_key = Bytes::from(vec![b'K'; 70_000]);
        let big_val = Bytes::from(vec![b'V'; 100_000]);
        let record = BatchRecord {
            first_seq: 1,
            ops: vec![BatchOp::Put {
                cf_id: 5,
                key: big_key,
                value: big_val,
            }],
        };
        let decoded = BatchRecord::decode(&record.encode().unwrap()).unwrap();
        assert_eq!(decoded, record);
    }

    #[test]
    fn batch_rejects_empty_sequence_bounds_and_corruption() {
        let empty = BatchRecord {
            first_seq: 1,
            ops: vec![],
        };
        assert!(matches!(empty.encode(), Err(Error::InvalidArgument(_))));

        let zero_seq = BatchRecord {
            first_seq: 0,
            ops: vec![BatchOp::Delete {
                cf_id: 0,
                key: Bytes::from_static(b"k"),
            }],
        };
        assert!(matches!(zero_seq.encode(), Err(Error::InvalidState(_))));

        let overflow = BatchRecord {
            first_seq: SEQUENCE_LIMIT - 1,
            ops: vec![
                BatchOp::Delete {
                    cf_id: 0,
                    key: Bytes::from_static(b"a"),
                },
                BatchOp::Delete {
                    cf_id: 0,
                    key: Bytes::from_static(b"b"),
                },
            ],
        };
        assert!(matches!(overflow.encode(), Err(Error::InvalidState(_))));

        // 非法 op_tag, 截断与尾部多余字节
        let mut valid = BatchRecord {
            first_seq: 10,
            ops: vec![BatchOp::Delete {
                cf_id: 0,
                key: Bytes::from_static(b"abc"),
            }],
        }
        .encode()
        .unwrap();
        let mut bad_tag = valid.clone();
        bad_tag[12] = 99;
        assert!(matches!(
            BatchRecord::decode(&bad_tag),
            Err(Error::Corruption(_))
        ));
        assert!(matches!(
            BatchRecord::decode(&valid[..valid.len() - 1]),
            Err(Error::Corruption(_))
        ));
        valid.push(0xAA);
        assert!(matches!(
            BatchRecord::decode(&valid),
            Err(Error::Corruption(_))
        ));
    }
}
