//! 双向 `MemTableIterator`, 实现 `common::InternalIterator`.

use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use crossbeam_skiplist::SkipMap;

use crate::common::{InternalIterator, Result, ValueType, encode_internal_key_buffered};
use crate::memtable::mem_key::{MemKey, MemKeyLike, MemKeyLookup};

/// 独立 `'static` 生命周期的双向跳表迭代器.
pub struct MemTableIterator {
    map: Arc<SkipMap<MemKey, Bytes>>,
    current: Option<(Bytes, Bytes)>,
}

impl MemTableIterator {
    pub fn new(map: Arc<SkipMap<MemKey, Bytes>>) -> Self {
        Self { map, current: None }
    }
}

fn extract_pair(
    entry: Option<crossbeam_skiplist::map::Entry<'_, MemKey, Bytes>>,
) -> Option<(Bytes, Bytes)> {
    entry.map(|e| (e.key().clone_bytes(), e.value().clone()))
}

impl InternalIterator for MemTableIterator {
    fn valid(&self) -> bool {
        self.current.is_some()
    }

    fn seek_to_first(&mut self) {
        self.current = extract_pair(self.map.front());
    }

    fn seek_to_last(&mut self) {
        self.current = extract_pair(self.map.back());
    }

    fn seek(&mut self, target: &[u8]) {
        if target.len() >= 8 {
            let bound: &dyn MemKeyLike = &MemKeyLookup(target);
            self.current = extract_pair(
                self.map
                    .lower_bound::<dyn MemKeyLike>(Bound::Included(bound)),
            );
        } else {
            encode_internal_key_buffered(
                target,
                crate::common::MAX_SEQUENCE,
                ValueType::Put,
                |k| {
                    let bound: &dyn MemKeyLike = &MemKeyLookup(k);
                    self.current = extract_pair(
                        self.map
                            .lower_bound::<dyn MemKeyLike>(Bound::Included(bound)),
                    );
                },
            );
        }
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        if target.len() >= 8 {
            let bound: &dyn MemKeyLike = &MemKeyLookup(target);
            self.current = extract_pair(
                self.map
                    .upper_bound::<dyn MemKeyLike>(Bound::Included(bound)),
            );
        } else {
            encode_internal_key_buffered(target, 0, ValueType::RangeDelete, |k| {
                let bound: &dyn MemKeyLike = &MemKeyLookup(k);
                self.current = extract_pair(
                    self.map
                        .upper_bound::<dyn MemKeyLike>(Bound::Included(bound)),
                );
            });
        }
    }

    fn next(&mut self) {
        let Some((cur_key, _)) = self.current.as_ref() else {
            return;
        };
        let bound: &dyn MemKeyLike = &MemKeyLookup(cur_key.as_ref());
        self.current = extract_pair(
            self.map
                .lower_bound::<dyn MemKeyLike>(Bound::Excluded(bound)),
        );
    }

    fn prev(&mut self) {
        let Some((cur_key, _)) = self.current.as_ref() else {
            return;
        };
        let bound: &dyn MemKeyLike = &MemKeyLookup(cur_key.as_ref());
        self.current = extract_pair(
            self.map
                .upper_bound::<dyn MemKeyLike>(Bound::Excluded(bound)),
        );
    }

    fn key(&self) -> &[u8] {
        self.current
            .as_ref()
            .map(|(k, _)| k.as_ref())
            .unwrap_or(&[])
    }

    fn value(&self) -> &[u8] {
        self.current
            .as_ref()
            .map(|(_, v)| v.as_ref())
            .unwrap_or(&[])
    }

    fn status(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{encode_internal_key, extract_user_key};
    use crate::memtable::table::MemTable;

    #[test]
    fn empty_memtable_iterator_safe_bounds() {
        let mem = MemTable::new(1, 1);
        let mut it = mem.iter();
        assert!(!it.valid());
        assert!(it.key().is_empty());
        assert!(it.value().is_empty());
        assert!(it.status().is_ok());

        it.seek_to_first();
        assert!(!it.valid());
        it.seek_to_last();
        assert!(!it.valid());
        it.seek(b"abc");
        assert!(!it.valid());
        it.seek_for_prev(b"abc");
        assert!(!it.valid());
        it.next();
        it.prev();
        assert!(!it.valid());
    }

    #[test]
    fn bidirectional_scan_seek_and_alternating_steps() {
        let mem = MemTable::new(1, 1);
        mem.put(b"a", b"va1", 1).unwrap();
        mem.put(b"b", b"vb1", 2).unwrap();
        mem.put(b"b", b"vb2", 5).unwrap();
        mem.put(b"d", b"vd1", 3).unwrap();

        let mut it = mem.iter();
        let mut forward = Vec::new();
        it.seek_to_first();
        while it.valid() {
            forward.push((it.key().to_vec(), it.value().to_vec()));
            it.next();
        }
        assert_eq!(forward.len(), 4);
        assert_eq!(extract_user_key(&forward[1].0), b"b");
        assert_eq!(forward[1].1, b"vb2");
        assert_eq!(forward[2].1, b"vb1");

        let mut backward = Vec::new();
        it.seek_to_last();
        while it.valid() {
            backward.push((it.key().to_vec(), it.value().to_vec()));
            it.prev();
        }
        backward.reverse();
        assert_eq!(forward, backward);

        // seek 与 seek_for_prev 间隙定位
        it.seek(&encode_internal_key(b"c", 10, ValueType::Put));
        assert!(it.valid());
        assert_eq!(extract_user_key(it.key()), b"d");

        it.seek_for_prev(&encode_internal_key(b"c", 10, ValueType::Put));
        assert!(it.valid());
        assert_eq!(it.value(), b"vb1");

        // next / prev 交替转向
        it.prev();
        assert_eq!(it.value(), b"vb2");
        it.next();
        assert_eq!(it.value(), b"vb1");

        // 越界
        it.seek(&encode_internal_key(b"z", 10, ValueType::Put));
        assert!(!it.valid());
    }
}
