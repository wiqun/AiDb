//! 双向 `MemTableIterator`, 实现 `common::InternalIterator`.

use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use crossbeam_skiplist::SkipMap;

use crate::common::{InternalIterator, Result, ValueType, encode_internal_key_buffered};
use crate::memtable::mem_key::{MemKey, MemKeyLike, MemKeyLookup};

const CHUNK_SIZE: usize = 64;

/// 独立 `'static` 生命周期的双向跳表迭代器 (64 条 Chunked Cursor 摊销 $O(\log N)$ 查找).
pub struct MemTableIterator {
    map: Arc<SkipMap<MemKey, Bytes>>,
    chunk: Vec<(MemKey, Bytes)>,
    pos: usize,
    key_buf: Vec<u8>,
    valid: bool,
}

impl MemTableIterator {
    pub fn new(map: Arc<SkipMap<MemKey, Bytes>>) -> Self {
        Self {
            map,
            chunk: Vec::with_capacity(CHUNK_SIZE),
            pos: 0,
            key_buf: Vec::with_capacity(64),
            valid: false,
        }
    }

    fn invalidate(&mut self) {
        self.chunk.clear();
        self.pos = 0;
        self.valid = false;
    }

    fn sync_current_key(&mut self) {
        if let Some((mk, _)) = self.chunk.get(self.pos) {
            encode_mem_key_into(mk, &mut self.key_buf);
            self.valid = true;
        } else {
            self.valid = false;
        }
    }

    fn finish_chunk(&mut self, pos: usize) {
        self.pos = pos;
        self.sync_current_key();
    }
}

fn fill_forward_chunk(
    chunk: &mut Vec<(MemKey, Bytes)>,
    first: Option<crossbeam_skiplist::map::Entry<'_, MemKey, Bytes>>,
) {
    chunk.clear();
    let mut cur = first;
    while let Some(entry) = cur {
        chunk.push((entry.key().clone(), entry.value().clone()));
        if chunk.len() >= CHUNK_SIZE {
            break;
        }
        cur = entry.next();
    }
}

fn fill_backward_chunk(
    chunk: &mut Vec<(MemKey, Bytes)>,
    last: Option<crossbeam_skiplist::map::Entry<'_, MemKey, Bytes>>,
) {
    chunk.clear();
    let mut cur = last;
    while let Some(entry) = cur {
        chunk.push((entry.key().clone(), entry.value().clone()));
        if chunk.len() >= CHUNK_SIZE {
            break;
        }
        cur = entry.prev();
    }
    chunk.reverse();
}

#[inline]
fn encode_mem_key_into(mk: &MemKey, out: &mut Vec<u8>) {
    out.clear();
    let uk = mk.user_key();
    out.reserve(uk.len() + 8);
    out.extend_from_slice(uk);
    out.extend_from_slice(&mk.packed().to_be_bytes());
}

impl InternalIterator for MemTableIterator {
    fn valid(&self) -> bool {
        self.valid
    }

    fn seek_to_first(&mut self) {
        fill_forward_chunk(&mut self.chunk, self.map.front());
        self.finish_chunk(0);
    }

    fn seek_to_last(&mut self) {
        fill_backward_chunk(&mut self.chunk, self.map.back());
        let pos = self.chunk.len().saturating_sub(1);
        self.finish_chunk(pos);
    }

    fn seek(&mut self, target: &[u8]) {
        if target.len() >= 8 {
            let bound: &dyn MemKeyLike = &MemKeyLookup(target);
            let first = self
                .map
                .lower_bound::<dyn MemKeyLike>(Bound::Included(bound));
            fill_forward_chunk(&mut self.chunk, first);
            self.finish_chunk(0);
        } else {
            let map = &self.map;
            let chunk = &mut self.chunk;
            encode_internal_key_buffered(
                target,
                crate::common::MAX_SEQUENCE,
                ValueType::Put,
                |k| {
                    let bound: &dyn MemKeyLike = &MemKeyLookup(k);
                    let first = map.lower_bound::<dyn MemKeyLike>(Bound::Included(bound));
                    fill_forward_chunk(chunk, first);
                },
            );
            self.finish_chunk(0);
        }
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        if target.len() >= 8 {
            let bound: &dyn MemKeyLike = &MemKeyLookup(target);
            let last = self
                .map
                .upper_bound::<dyn MemKeyLike>(Bound::Included(bound));
            fill_backward_chunk(&mut self.chunk, last);
        } else {
            let map = &self.map;
            let chunk = &mut self.chunk;
            encode_internal_key_buffered(target, 0, ValueType::RangeDelete, |k| {
                let bound: &dyn MemKeyLike = &MemKeyLookup(k);
                let last = map.upper_bound::<dyn MemKeyLike>(Bound::Included(bound));
                fill_backward_chunk(chunk, last);
            });
        }
        let pos = self.chunk.len().saturating_sub(1);
        self.finish_chunk(pos);
    }

    fn next(&mut self) {
        if !self.valid {
            return;
        }
        if self.pos + 1 < self.chunk.len() {
            self.pos += 1;
            self.sync_current_key();
            return;
        }
        let Some((last_key, _)) = self.chunk.last() else {
            self.invalidate();
            return;
        };
        let bound: &dyn MemKeyLike = last_key;
        let next_entry = self
            .map
            .lower_bound::<dyn MemKeyLike>(Bound::Excluded(bound));
        let mut next_chunk = std::mem::take(&mut self.chunk);
        fill_forward_chunk(&mut next_chunk, next_entry);
        self.chunk = next_chunk;
        self.finish_chunk(0);
    }

    fn prev(&mut self) {
        if !self.valid {
            return;
        }
        if self.pos > 0 {
            self.pos -= 1;
            self.sync_current_key();
            return;
        }
        let Some((first_key, _)) = self.chunk.first() else {
            self.invalidate();
            return;
        };
        let bound: &dyn MemKeyLike = first_key;
        let prev_entry = self
            .map
            .upper_bound::<dyn MemKeyLike>(Bound::Excluded(bound));
        let mut prev_chunk = std::mem::take(&mut self.chunk);
        fill_backward_chunk(&mut prev_chunk, prev_entry);
        self.chunk = prev_chunk;
        let pos = self.chunk.len().saturating_sub(1);
        self.finish_chunk(pos);
    }

    fn key(&self) -> &[u8] {
        if self.valid { &self.key_buf } else { &[] }
    }

    fn value(&self) -> &[u8] {
        if self.valid {
            self.chunk
                .get(self.pos)
                .map(|(_, v)| v.as_ref())
                .unwrap_or(&[])
        } else {
            &[]
        }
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

    #[test]
    fn chunked_cursor_crosses_chunks_and_matches_for_each_entry() {
        let mem = MemTable::new(9, 1);
        for i in 0..220u64 {
            let k = format!("ck_{i:04}");
            let v = format!("val_{i:04}");
            if i % 10 == 0 {
                mem.delete(k.as_bytes(), i + 1).unwrap();
            } else {
                mem.put(k.as_bytes(), v.as_bytes(), i + 1).unwrap();
            }
        }
        let imm = mem.freeze();

        let mut via_for_each = Vec::new();
        imm.for_each_entry(|uk, seq, vt, val| -> Result<()> {
            via_for_each.push((encode_internal_key(uk, seq, vt), val.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(via_for_each.len(), 220);

        let mut it = imm.iter();
        let mut forward = Vec::new();
        it.seek_to_first();
        while it.valid() {
            forward.push((it.key().to_vec(), it.value().to_vec()));
            it.next();
        }
        assert_eq!(forward, via_for_each);

        let mut backward = Vec::new();
        it.seek_to_last();
        while it.valid() {
            backward.push((it.key().to_vec(), it.value().to_vec()));
            it.prev();
        }
        backward.reverse();
        assert_eq!(backward, via_for_each);

        // 跨越 Chunk 边界 (64) 来回切换方向
        it.seek(&encode_internal_key(b"ck_0063", 500, ValueType::Put));
        assert!(it.valid());
        assert_eq!(extract_user_key(it.key()), b"ck_0063");
        it.next();
        assert_eq!(extract_user_key(it.key()), b"ck_0064");
        it.prev();
        assert_eq!(extract_user_key(it.key()), b"ck_0063");
        it.prev();
        assert_eq!(extract_user_key(it.key()), b"ck_0062");
    }
}
