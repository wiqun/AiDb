//! 纯 Safe Rust 零堆分配跳表键抽象 (`MemKey`, `MemKeyLike`, `MemKeyLookup`).

use std::borrow::Borrow;
use std::cmp::Ordering;

use bytes::Bytes;

use crate::common::{SequenceNumber, ValueType, compare_internal_key, encode_internal_key};

const INLINE_KEY_CAP: usize = 30;

/// 统一借用键接口, 使 `SkipMap` 支持以栈上借用切片零堆分配查找.
pub trait MemKeyLike {
    fn as_internal_bytes(&self) -> &[u8];
}

impl<'a> PartialEq for dyn MemKeyLike + 'a {
    fn eq(&self, other: &Self) -> bool {
        compare_internal_key(self.as_internal_bytes(), other.as_internal_bytes()) == Ordering::Equal
    }
}

impl<'a> Eq for dyn MemKeyLike + 'a {}

impl<'a> PartialOrd for dyn MemKeyLike + 'a {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<'a> Ord for dyn MemKeyLike + 'a {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_internal_key(self.as_internal_bytes(), other.as_internal_bytes())
    }
}

/// 存储在 `SkipMap` 中的不可变 `InternalKey` 包装: 短键 (`<= 30B`) 栈内联零堆分配, 长键回退堆切片.
#[derive(Debug, Clone, Eq)]
pub enum MemKey {
    Inline { len: u8, buf: [u8; INLINE_KEY_CAP] },
    Heap(Box<[u8]>),
}

impl MemKey {
    /// 直接编码 `(user_key, seq, value_type)` 为 `MemKey`, `user_key <= 22B` 零堆分配.
    #[inline]
    pub fn encode_internal(user_key: &[u8], seq: SequenceNumber, value_type: ValueType) -> Self {
        let total = user_key.len() + 8;
        if total <= INLINE_KEY_CAP {
            let mut buf = [0u8; INLINE_KEY_CAP];
            buf[..user_key.len()].copy_from_slice(user_key);
            let packed = (!(seq << 8) & !0xff) | u64::from(value_type as u8);
            buf[user_key.len()..total].copy_from_slice(&packed.to_be_bytes());
            Self::Inline {
                len: total as u8,
                buf,
            }
        } else {
            Self::Heap(encode_internal_key(user_key, seq, value_type).into_boxed_slice())
        }
    }

    pub fn from_bytes(bytes: Bytes) -> Self {
        if bytes.len() <= INLINE_KEY_CAP {
            let mut buf = [0u8; INLINE_KEY_CAP];
            buf[..bytes.len()].copy_from_slice(&bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(bytes.to_vec().into_boxed_slice())
        }
    }

    pub fn from_vec(vec: Vec<u8>) -> Self {
        if vec.len() <= INLINE_KEY_CAP {
            let mut buf = [0u8; INLINE_KEY_CAP];
            buf[..vec.len()].copy_from_slice(&vec);
            Self::Inline {
                len: vec.len() as u8,
                buf,
            }
        } else {
            Self::Heap(vec.into_boxed_slice())
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(bytes) => bytes.as_ref(),
        }
    }

    #[inline]
    pub fn clone_bytes(&self) -> Bytes {
        Bytes::copy_from_slice(self.as_bytes())
    }
}

impl MemKeyLike for MemKey {
    #[inline]
    fn as_internal_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl PartialEq for MemKey {
    fn eq(&self, other: &Self) -> bool {
        compare_internal_key(self.as_bytes(), other.as_bytes()) == Ordering::Equal
    }
}

impl PartialOrd for MemKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MemKey {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_internal_key(self.as_bytes(), other.as_bytes())
    }
}

impl<'a> Borrow<dyn MemKeyLike + 'a> for MemKey {
    fn borrow(&self) -> &(dyn MemKeyLike + 'a) {
        self
    }
}

/// 栈上零堆分配查找键视图.
#[derive(Debug, Clone, Copy)]
pub struct MemKeyLookup<'a>(pub &'a [u8]);

impl MemKeyLike for MemKeyLookup<'_> {
    fn as_internal_bytes(&self) -> &[u8] {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ValueType, encode_internal_key};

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
                assert_eq!(mk.as_bytes(), raw.as_slice());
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
}
