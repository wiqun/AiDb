//! 纯 Safe Rust 零堆分配跳表键抽象 (`MemKey`, `MemKeyLike`, `MemKeyLookupParts`, `MemKeyLookup`).

use std::borrow::Borrow;
use std::cmp::Ordering;

use bytes::{BufMut, Bytes, BytesMut};

use crate::common::{SequenceNumber, ValueType};

const INLINE_USER_CAP: usize = 22;

#[inline]
pub(crate) fn pack_trailer(seq: SequenceNumber, value_type: ValueType) -> u64 {
    (!(seq << 8) & !0xff) | u64::from(value_type as u8)
}

#[inline]
fn unpack_trailer(tail: &[u8]) -> u64 {
    if let Ok(arr) = <[u8; 8]>::try_from(tail) {
        u64::from_be_bytes(arr)
    } else {
        0
    }
}

/// 统一借用键接口, 使 `SkipMap` 支持以 `(user_key, packed_trailer)` 零堆分配零编码查找.
pub trait MemKeyLike {
    fn key_parts(&self) -> (&[u8], u64);
}

impl<'a> PartialEq for dyn MemKeyLike + 'a {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl<'a> Eq for dyn MemKeyLike + 'a {}

impl<'a> PartialOrd for dyn MemKeyLike + 'a {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a> Ord for dyn MemKeyLike + 'a {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        let (au, ap) = self.key_parts();
        let (bu, bp) = other.key_parts();
        au.cmp(bu).then_with(|| ap.cmp(&bp))
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum InlineUserKey {
    Inline { len: u8, buf: [u8; INLINE_USER_CAP] },
    Heap(Box<[u8]>),
}

impl InlineUserKey {
    #[inline]
    fn from_slice(user_key: &[u8]) -> Self {
        if user_key.len() <= INLINE_USER_CAP {
            let mut buf = [0u8; INLINE_USER_CAP];
            buf[..user_key.len()].copy_from_slice(user_key);
            Self::Inline {
                len: user_key.len() as u8,
                buf,
            }
        } else {
            Self::Heap(Box::from(user_key))
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(bytes) => bytes.as_ref(),
        }
    }
}

/// 存储在 `SkipMap` 中的固定 32B 结构化 `InternalKey`: `user_key <= 22B` 栈内联零堆分配.
#[derive(Debug, Clone, Eq)]
pub struct MemKey {
    packed: u64,
    user_key: InlineUserKey,
}

impl MemKey {
    /// 直接编码 `(user_key, seq, value_type)` 为 `MemKey`, `user_key <= 22B` 零堆分配.
    #[inline]
    pub fn encode_internal(user_key: &[u8], seq: SequenceNumber, value_type: ValueType) -> Self {
        Self {
            packed: pack_trailer(seq, value_type),
            user_key: InlineUserKey::from_slice(user_key),
        }
    }

    pub fn from_bytes(bytes: Bytes) -> Self {
        Self::from_slice(&bytes)
    }

    pub fn from_vec(vec: Vec<u8>) -> Self {
        Self::from_slice(&vec)
    }

    fn from_slice(raw: &[u8]) -> Self {
        if raw.len() >= 8 {
            let split = raw.len() - 8;
            Self {
                packed: unpack_trailer(&raw[split..]),
                user_key: InlineUserKey::from_slice(&raw[..split]),
            }
        } else {
            Self {
                packed: 0,
                user_key: InlineUserKey::from_slice(raw),
            }
        }
    }

    #[inline]
    pub fn user_key(&self) -> &[u8] {
        self.user_key.as_slice()
    }

    #[inline]
    pub fn packed(&self) -> u64 {
        self.packed
    }

    #[inline]
    pub fn sequence(&self) -> SequenceNumber {
        (!self.packed) >> 8
    }

    #[inline]
    pub fn value_type_raw(&self) -> u8 {
        (self.packed & 0xff) as u8
    }

    #[inline]
    pub fn clone_bytes(&self) -> Bytes {
        let uk = self.user_key();
        let mut buf = BytesMut::with_capacity(uk.len() + 8);
        buf.put_slice(uk);
        buf.put_slice(&self.packed.to_be_bytes());
        buf.freeze()
    }
}

impl MemKeyLike for MemKey {
    #[inline]
    fn key_parts(&self) -> (&[u8], u64) {
        (self.user_key(), self.packed)
    }
}

impl PartialEq for MemKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl PartialOrd for MemKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MemKey {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        let (au, ap) = self.key_parts();
        let (bu, bp) = other.key_parts();
        au.cmp(bu).then_with(|| ap.cmp(&bp))
    }
}

impl<'a> Borrow<dyn MemKeyLike + 'a> for MemKey {
    #[inline]
    fn borrow(&self) -> &(dyn MemKeyLike + 'a) {
        self
    }
}

/// 零编码零堆分配结构化点查键视图.
#[derive(Debug, Clone, Copy)]
pub struct MemKeyLookupParts<'a> {
    pub user_key: &'a [u8],
    pub packed: u64,
}

impl<'a> MemKeyLookupParts<'a> {
    #[inline]
    pub fn new(user_key: &'a [u8], seq: SequenceNumber, value_type: ValueType) -> Self {
        Self {
            user_key,
            packed: pack_trailer(seq, value_type),
        }
    }
}

impl MemKeyLike for MemKeyLookupParts<'_> {
    #[inline]
    fn key_parts(&self) -> (&[u8], u64) {
        (self.user_key, self.packed)
    }
}

/// 栈上零堆分配已编码 `InternalKey` 查找键视图 (供迭代器 `seek` 复用).
#[derive(Debug, Clone, Copy)]
pub struct MemKeyLookup<'a>(pub &'a [u8]);

impl MemKeyLike for MemKeyLookup<'_> {
    #[inline]
    fn key_parts(&self) -> (&[u8], u64) {
        if self.0.len() >= 8 {
            let split = self.0.len() - 8;
            (&self.0[..split], unpack_trailer(&self.0[split..]))
        } else {
            (self.0, 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ValueType, compare_internal_key, encode_internal_key};

    #[test]
    fn mem_key_ordering_matches_compare_internal_key() {
        let keys = [
            encode_internal_key(b"a", 10, ValueType::Put),
            encode_internal_key(b"a", 10, ValueType::Delete),
            encode_internal_key(b"a", 5, ValueType::Merge),
            encode_internal_key(b"b", 100, ValueType::Put),
        ];

        for i in 0..keys.len() {
            for j in 0..keys.len() {
                let expected = compare_internal_key(&keys[i], &keys[j]);
                let mk_i = MemKey::from_vec(keys[i].clone());
                let mk_j = MemKey::from_vec(keys[j].clone());
                assert_eq!(mk_i.cmp(&mk_j), expected);

                let lk_i: &dyn MemKeyLike = &MemKeyLookup(&keys[i]);
                let lk_j: &dyn MemKeyLike = &MemKeyLookup(&keys[j]);
                assert_eq!(lk_i.cmp(lk_j), expected);
            }
        }
    }

    #[test]
    fn mem_key_inline_and_heap_boundary_ordering() {
        assert!(std::mem::size_of::<MemKey>() <= 32);
        let lens = [0usize, 16, 22, 23, 300];
        let mut built = Vec::new();
        for len in lens {
            let uk = vec![b'a' + (len % 26) as u8; len];
            for (seq, vt) in [
                (100, ValueType::Put),
                (50, ValueType::Delete),
                (10, ValueType::Merge),
            ] {
                let raw = encode_internal_key(&uk, seq, vt);
                let mk = MemKey::encode_internal(&uk, seq, vt);
                assert_eq!(mk.clone_bytes().as_ref(), raw.as_slice());
                built.push((raw, mk));
            }
        }
        for (ra, ma) in &built {
            for (rb, mb) in &built {
                let expected = compare_internal_key(ra, rb);
                assert_eq!(ma.cmp(mb), expected);
                let lk_a: &dyn MemKeyLike = &MemKeyLookup(ra);
                let lk_b: &dyn MemKeyLike = mb;
                assert_eq!(lk_a.cmp(lk_b), expected);
            }
        }
    }

    #[test]
    fn mem_key_parts_zero_encode_lookup_matches_internal_key_order() {
        assert!(std::mem::size_of::<MemKey>() <= 32);
        let lens = [0usize, 16, 22, 23, 300];
        let seqs = [1u64, 50, crate::common::MAX_SEQUENCE];
        let vtypes = [
            ValueType::Put,
            ValueType::Delete,
            ValueType::Merge,
            ValueType::RangeDelete,
        ];
        let mut samples = Vec::new();
        for len in lens {
            let uk = vec![b'k' + (len % 11) as u8; len];
            for &seq in &seqs {
                for &vt in &vtypes {
                    let raw = encode_internal_key(&uk, seq, vt);
                    let mk = MemKey::encode_internal(&uk, seq, vt);
                    samples.push((raw, mk, uk.clone(), seq, vt));
                }
            }
        }
        for (ra, ma, uka, seq_a, vt_a) in &samples {
            let pa = MemKeyLookupParts::new(uka, *seq_a, *vt_a);
            for (rb, mb, ukb, seq_b, vt_b) in &samples {
                let pb = MemKeyLookupParts::new(ukb, *seq_b, *vt_b);
                let expected = compare_internal_key(ra, rb);
                assert_eq!(ma.cmp(mb), expected);
                let la: &dyn MemKeyLike = &pa;
                let lb: &dyn MemKeyLike = mb;
                assert_eq!(la.cmp(lb), expected);
                assert_eq!(la.cmp(&pb), expected);
            }
        }
    }
}
