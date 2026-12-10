//! InternalKey 编码, 解码与比较基元.

use std::cmp::Ordering;

use crate::common::error::{Error, Result};

/// 全局单调逻辑版本号类型 (有效位宽为低 56 位).
pub type SequenceNumber = u64;

/// 合法 `SequenceNumber` 上界 (不含).
pub const SEQUENCE_LIMIT: SequenceNumber = 1 << 56;

/// 非快照读默认使用的最大可见序列号 (`2^56 - 1`).
pub const MAX_SEQUENCE: SequenceNumber = SEQUENCE_LIMIT - 1;

/// 点查 seek 构造目标 `InternalKey` 使用的最小 `ValueType`.
pub const K_TYPE_SEEK: u8 = 0;

/// 内部键值操作类型.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ValueType {
    Put = 0,
    Delete = 1,
    Merge = 2,
    RangeDelete = 3,
}

impl TryFrom<u8> for ValueType {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Put),
            1 => Ok(Self::Delete),
            2 => Ok(Self::Merge),
            3 => Ok(Self::RangeDelete),
            _ => Err(Error::Corruption(format!("unknown ValueType: {value}"))),
        }
    }
}

/// 校验 `SequenceNumber` 未超出 56 位编码上限.
#[inline]
pub fn check_sequence(seq: SequenceNumber) -> Result<()> {
    if seq >= SEQUENCE_LIMIT {
        return Err(Error::InvalidState(format!(
            "sequence overflow: {seq} >= 2^56"
        )));
    }
    Ok(())
}

/// 将 `user_key`, `seq` 与 `value_type` 编码为 `InternalKey` 字节向量.
pub fn encode_internal_key(user_key: &[u8], seq: SequenceNumber, value_type: ValueType) -> Vec<u8> {
    let mut buf = Vec::with_capacity(user_key.len() + 8);
    buf.extend_from_slice(user_key);
    write_key_trailer(&mut buf, seq, value_type);
    buf
}

/// 短键优先在栈缓冲区 `[u8; 256]` 编码 `InternalKey` 并传递切片至闭包, 消除堆分配.
pub fn encode_internal_key_buffered<F, R>(
    user_key: &[u8],
    seq: SequenceNumber,
    value_type: ValueType,
    f: F,
) -> R
where
    F: FnOnce(&[u8]) -> R,
{
    let target_len = user_key.len() + 8;
    if target_len <= 256 {
        let mut buf = [0u8; 256];
        buf[..user_key.len()].copy_from_slice(user_key);
        let packed = (!(seq << 8) & !0xff) | u64::from(value_type as u8);
        buf[user_key.len()..target_len].copy_from_slice(&packed.to_be_bytes());
        f(&buf[..target_len])
    } else {
        let encoded = encode_internal_key(user_key, seq, value_type);
        f(&encoded)
    }
}

#[inline]
fn write_key_trailer(buf: &mut Vec<u8>, seq: SequenceNumber, value_type: ValueType) {
    let packed = (!(seq << 8) & !0xff) | u64::from(value_type as u8);
    buf.extend_from_slice(&packed.to_be_bytes());
}

/// 从 `InternalKey` 切片提取 `user_key` (不足 8B 时回退完整切片).
#[inline]
pub fn extract_user_key(internal_key: &[u8]) -> &[u8] {
    if internal_key.len() >= 8 {
        &internal_key[..internal_key.len() - 8]
    } else {
        internal_key
    }
}

/// 从 `InternalKey` 切片提取 `SequenceNumber`.
#[inline]
pub fn extract_sequence(internal_key: &[u8]) -> Result<SequenceNumber> {
    if internal_key.len() < 8 {
        return Err(Error::Corruption("InternalKey too short".into()));
    }
    let tail_start = internal_key.len() - 8;
    let tail: [u8; 8] = internal_key[tail_start..]
        .try_into()
        .map_err(|_| Error::Corruption("InternalKey trailer slice error".into()))?;
    let packed = u64::from_be_bytes(tail);
    Ok((!packed) >> 8)
}

/// 从 `InternalKey` 切片提取 `ValueType`.
#[inline]
pub fn extract_value_type(internal_key: &[u8]) -> Result<ValueType> {
    let Some(&last) = internal_key.last() else {
        return Err(Error::Corruption("InternalKey is empty".into()));
    };
    if internal_key.len() < 8 {
        return Err(Error::Corruption("InternalKey too short".into()));
    }
    ValueType::try_from(last)
}

/// 解码完整 `InternalKey` 并校验合法性.
pub fn decode_internal_key(encoded: &[u8]) -> Result<(Vec<u8>, SequenceNumber, ValueType)> {
    let value_type = extract_value_type(encoded)?;
    let seq = extract_sequence(encoded)?;
    check_sequence(seq)?;
    let user_key = extract_user_key(encoded).to_vec();
    Ok((user_key, seq, value_type))
}

/// 比较两段 `InternalKey`: `(user_key ASC, sequence DESC, value_type ASC)`.
#[inline]
pub fn compare_internal_key(a: &[u8], b: &[u8]) -> Ordering {
    if a.len() >= 8 && b.len() >= 8 {
        let au = &a[..a.len() - 8];
        let bu = &b[..b.len() - 8];
        return match au.cmp(bu) {
            Ordering::Equal => a[a.len() - 8..].cmp(&b[b.len() - 8..]),
            other => other,
        };
    }
    match extract_user_key(a).cmp(extract_user_key(b)) {
        Ordering::Equal => {
            let ta = a.get(a.len().saturating_sub(8)..).unwrap_or(a);
            let tb = b.get(b.len().saturating_sub(8)..).unwrap_or(b);
            // 7B 高位已按 !seq 大端编码, 但最低字节 value_type 未取反, 可直接字典序比较 8B 尾部.
            ta.cmp(tb)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_key_ordering_and_buffered_match() {
        let k1 = encode_internal_key(b"apple", 10, ValueType::Put);
        let k2 = encode_internal_key(b"apple", 10, ValueType::Delete);
        let k3 = encode_internal_key(b"apple", 5, ValueType::Put);
        let k4 = encode_internal_key(b"banana", 100, ValueType::Put);

        assert_eq!(compare_internal_key(&k1, &k2), Ordering::Less);
        assert_eq!(compare_internal_key(&k2, &k3), Ordering::Less);
        assert_eq!(compare_internal_key(&k3, &k4), Ordering::Less);

        encode_internal_key_buffered(b"apple", 10, ValueType::Put, |slice| {
            assert_eq!(slice, k1.as_slice());
        });

        let long_key = vec![b'x'; 300];
        let heap = encode_internal_key(&long_key, 42, ValueType::Merge);
        encode_internal_key_buffered(&long_key, 42, ValueType::Merge, |slice| {
            assert_eq!(slice, heap.as_slice());
        });
    }

    #[test]
    fn sequence_bounds_and_corruption_rejected() {
        assert!(check_sequence(MAX_SEQUENCE).is_ok());
        assert!(matches!(
            check_sequence(SEQUENCE_LIMIT),
            Err(Error::InvalidState(_))
        ));
        assert!(matches!(
            decode_internal_key(&[1, 2, 3]),
            Err(Error::Corruption(_))
        ));

        let mut bad_type = encode_internal_key(b"k", 1, ValueType::Put);
        let last_idx = bad_type.len() - 1;
        bad_type[last_idx] = 99;
        assert!(matches!(
            decode_internal_key(&bad_type),
            Err(Error::Corruption(_))
        ));
    }
}
