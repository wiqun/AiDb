//! 纯 Safe Rust 零堆分配跳表键抽象 (`MemKey`, `MemKeyLike`, `MemKeyLookup`).

use std::borrow::Borrow;
use std::cmp::Ordering;

use bytes::Bytes;

use crate::common::compare_internal_key;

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

/// 存储在 `SkipMap` 中的不可变 `InternalKey` 所有权包装.
#[derive(Debug, Clone, Eq)]
pub struct MemKey(Bytes);

impl MemKey {
    pub fn from_bytes(bytes: Bytes) -> Self {
        Self(bytes)
    }

    pub fn from_vec(vec: Vec<u8>) -> Self {
        Self(Bytes::from(vec))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }

    pub fn clone_bytes(&self) -> Bytes {
        self.0.clone()
    }
}

impl MemKeyLike for MemKey {
    fn as_internal_bytes(&self) -> &[u8] {
        self.0.as_ref()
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
}
