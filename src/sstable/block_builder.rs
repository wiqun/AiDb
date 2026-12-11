//! 零分配复用缓冲的 `BlockBuilder` 与块内 Hash Index 构建器.

use std::cmp::Ordering;

use crate::common::{
    MAX_SEQUENCE, ValueType, compare_internal_key, encode_internal_key, encode_varint32,
    extract_user_key,
};

pub(crate) const HASH_INDEX_BIT: u32 = 1 << 31;
pub(crate) const EMPTY_BUCKET: u8 = 254;
pub(crate) const COLLISION_BUCKET: u8 = 255;
pub(crate) const MAX_HASH_RESTARTS: usize = 253;
const HASH_BUCKETS_CAP: usize = 251;

#[derive(Clone, Copy)]
enum BucketState {
    Empty,
    Single {
        start: u32,
        len: u32,
        restart_idx: u8,
    },
    Collision,
}

/// 前缀压缩有序块构建器 (可用于 `DataBlock`, `IndexBlock` 与 `MetaIndexBlock`).
pub struct BlockBuilder {
    restart_interval: usize,
    enable_hash_index: bool,
    buffer: Vec<u8>,
    restarts: Vec<u32>,
    counter: usize,
    last_key: Vec<u8>,
    bucket_owners: Vec<BucketState>,
    touched_buckets: Vec<u8>,
    hash_keys: Vec<u8>,
    hash_disabled: bool,
    has_collision: bool,
    hash_out_buf: Vec<u8>,
    seen_scratch: Vec<Option<(u32, u32)>>,
}

impl BlockBuilder {
    pub fn new(restart_interval: usize, enable_hash_index: bool) -> Self {
        let interval = restart_interval.max(1);
        let bucket_owners = if enable_hash_index {
            vec![BucketState::Empty; HASH_BUCKETS_CAP]
        } else {
            Vec::new()
        };
        let mut restarts = Vec::with_capacity(32);
        restarts.push(0);
        Self {
            restart_interval: interval,
            enable_hash_index,
            buffer: Vec::with_capacity(4096),
            restarts,
            counter: 0,
            last_key: Vec::with_capacity(64),
            bucket_owners,
            touched_buckets: Vec::with_capacity(64),
            hash_keys: Vec::with_capacity(if enable_hash_index { 1024 } else { 0 }),
            hash_disabled: !enable_hash_index,
            has_collision: false,
            hash_out_buf: Vec::new(),
            seen_scratch: Vec::new(),
        }
    }

    /// 估算当前已累积块的字节占用.
    #[inline]
    pub fn estimated_size(&self) -> usize {
        self.buffer.len() + self.restarts.len() * 4 + 4
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// 重置全部内部游标与桶状态以复用已分配缓冲, 跨块零堆分配.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.restarts.clear();
        self.restarts.push(0);
        self.counter = 0;
        self.last_key.clear();
        for &b in &self.touched_buckets {
            self.bucket_owners[b as usize] = BucketState::Empty;
        }
        self.touched_buckets.clear();
        self.hash_keys.clear();
        self.hash_disabled = !self.enable_hash_index;
        self.has_collision = false;
    }

    /// 追加一条有序键值对.
    pub fn add(&mut self, key: &[u8], value: &[u8]) {
        let mut shared = 0usize;
        if self.counter < self.restart_interval {
            let min_len = self.last_key.len().min(key.len());
            while shared < min_len && self.last_key[shared] == key[shared] {
                shared += 1;
            }
        } else {
            self.restarts.push(self.buffer.len() as u32);
            self.counter = 0;
        }

        let non_shared = key.len() - shared;
        encode_varint32(&mut self.buffer, shared as u32);
        encode_varint32(&mut self.buffer, non_shared as u32);
        encode_varint32(&mut self.buffer, value.len() as u32);
        self.buffer.extend_from_slice(&key[shared..]);
        self.buffer.extend_from_slice(value);

        self.record_hash_entry(extract_user_key(key));
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.counter += 1;
    }

    fn record_hash_entry(&mut self, user_key: &[u8]) {
        if self.hash_disabled {
            return;
        }
        if self.restarts.len() > MAX_HASH_RESTARTS {
            self.hash_disabled = true;
            return;
        }
        let restart_idx = (self.restarts.len() - 1) as u8;
        let bucket = hash_user_key_bucket(user_key, self.bucket_owners.len());
        match self.bucket_owners[bucket] {
            BucketState::Empty => {
                let start = self.hash_keys.len() as u32;
                let len = user_key.len() as u32;
                self.hash_keys.extend_from_slice(user_key);
                self.bucket_owners[bucket] = BucketState::Single {
                    start,
                    len,
                    restart_idx,
                };
                self.touched_buckets.push(bucket as u8);
            }
            BucketState::Single { start, len, .. } => {
                let s = start as usize;
                let e = s + len as usize;
                if &self.hash_keys[s..e] != user_key {
                    self.bucket_owners[bucket] = BucketState::Collision;
                    self.has_collision = true;
                }
            }
            BucketState::Collision => {}
        }
    }

    /// 在内部缓冲完成块尾部封装并返回只读切片 (`reset()` 前有效).
    pub fn finish_slice(&mut self) -> &[u8] {
        let use_hash = self.enable_hash_index
            && !self.hash_disabled
            && !self.buffer.is_empty()
            && self.restarts.len() <= MAX_HASH_RESTARTS;

        if use_hash {
            self.build_hash_buckets();
            self.buffer.extend_from_slice(&self.hash_out_buf);
            self.buffer.push(self.hash_out_buf.len() as u8);
        }

        for &r in &self.restarts {
            self.buffer.extend_from_slice(&r.to_le_bytes());
        }
        let mut flags = self.restarts.len() as u32;
        if use_hash {
            flags |= HASH_INDEX_BIT;
        }
        self.buffer.extend_from_slice(&flags.to_le_bytes());
        &self.buffer
    }

    /// 结束当前块构建并移出序列化字节.
    pub fn finish(mut self) -> Vec<u8> {
        self.finish_slice();
        self.buffer
    }

    fn build_hash_buckets(&mut self) {
        let num_buckets = compute_bucket_count(self.restarts.len());
        if num_buckets == self.bucket_owners.len() || self.has_collision {
            self.hash_out_buf.clear();
            self.hash_out_buf
                .resize(self.bucket_owners.len(), EMPTY_BUCKET);
            for &b in &self.touched_buckets {
                self.hash_out_buf[b as usize] = match self.bucket_owners[b as usize] {
                    BucketState::Empty => EMPTY_BUCKET,
                    BucketState::Single { restart_idx, .. } => restart_idx,
                    BucketState::Collision => COLLISION_BUCKET,
                };
            }
            return;
        }

        self.hash_out_buf.clear();
        self.hash_out_buf.resize(num_buckets, EMPTY_BUCKET);
        self.seen_scratch.clear();
        self.seen_scratch.resize(num_buckets, None);
        for &tb in &self.touched_buckets {
            if let BucketState::Single {
                start,
                len,
                restart_idx,
            } = self.bucket_owners[tb as usize]
            {
                let s = start as usize;
                let e = s + len as usize;
                let user_key = &self.hash_keys[s..e];
                let b = hash_user_key_bucket(user_key, num_buckets);
                if self.hash_out_buf[b] == EMPTY_BUCKET {
                    self.hash_out_buf[b] = restart_idx;
                    self.seen_scratch[b] = Some((start, len));
                } else if let Some((ps, plen)) = self.seen_scratch[b] {
                    let prev = &self.hash_keys[ps as usize..ps as usize + plen as usize];
                    if prev != user_key {
                        self.hash_out_buf[b] = COLLISION_BUCKET;
                    }
                }
            }
        }
    }
}

fn compute_bucket_count(num_restarts: usize) -> usize {
    if num_restarts <= 8 {
        17
    } else if num_restarts <= 32 {
        61
    } else if num_restarts <= 96 {
        127
    } else {
        HASH_BUCKETS_CAP
    }
}

#[inline]
pub(crate) fn hash_user_key_bucket(user_key: &[u8], num_buckets: usize) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in user_key {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) % num_buckets
}

/// 构造满足 `start <= sep < limit` 的最短 `InternalKey` 分隔键并写入复用缓冲 `out`.
pub(crate) fn find_shortest_separator_into(start: &[u8], limit: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let start_user = extract_user_key(start);
    let limit_user = extract_user_key(limit);
    let min_len = start_user.len().min(limit_user.len());
    let mut diff_idx = 0usize;
    while diff_idx < min_len && start_user[diff_idx] == limit_user[diff_idx] {
        diff_idx += 1;
    }
    if diff_idx < min_len {
        let diff_byte = start_user[diff_idx];
        if diff_byte < u8::MAX && diff_byte + 1 < limit_user[diff_idx] {
            out.extend_from_slice(&start_user[..=diff_idx]);
            out[diff_idx] += 1;
            let packed = (!(MAX_SEQUENCE << 8) & !0xff) | u64::from(ValueType::Put as u8);
            out.extend_from_slice(&packed.to_be_bytes());
            if compare_internal_key(start, out) != Ordering::Greater
                && compare_internal_key(out, limit) == Ordering::Less
            {
                return;
            }
            out.clear();
        }
    }
    out.extend_from_slice(start);
}

/// 构造满足 `start <= sep < limit` 的最短 `InternalKey` 分隔键.
pub fn find_shortest_separator(start: &[u8], limit: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    find_shortest_separator_into(start, limit, &mut out);
    out
}

/// 构造不小于 `key` 的最短后继 `InternalKey` (用于最后一块索引).
pub fn find_short_successor(key: &[u8]) -> Vec<u8> {
    let user = extract_user_key(key);
    for (idx, &b) in user.iter().enumerate() {
        if b < u8::MAX {
            let mut succ = user[..=idx].to_vec();
            succ[idx] += 1;
            return encode_internal_key(&succ, MAX_SEQUENCE, ValueType::Put);
        }
    }
    key.to_vec()
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::common::{InternalIterator, ValueType, encode_internal_key};
    use crate::sstable::block::Block;

    #[test]
    fn block_builder_reset_reuses_buffers_and_preserves_hash_index() {
        let mut bb = BlockBuilder::new(2, true);

        for i in 0..10u32 {
            let k = encode_internal_key(format!("b1-{i:04}").as_bytes(), 5, ValueType::Put);
            bb.add(&k, b"v1");
        }
        let b1 = Block::from_bytes(Bytes::copy_from_slice(bb.finish_slice())).expect("b1");
        assert!(b1.hash_may_contain_user_key(b"b1-0003"));
        assert!(!b1.hash_may_contain_user_key(b"b2-0001"));

        bb.reset();
        for i in 0..540u32 {
            let k = encode_internal_key(format!("big-{i:04}").as_bytes(), 5, ValueType::Put);
            bb.add(&k, b"v");
        }
        let b2 = Block::from_bytes(Bytes::copy_from_slice(bb.finish_slice())).expect("b2");
        assert_eq!(b2.num_restarts(), 270);

        bb.reset();
        for i in 0..8u32 {
            let k = encode_internal_key(format!("b3-{i:04}").as_bytes(), 9, ValueType::Put);
            bb.add(&k, b"v3");
        }
        let b3 = Block::from_bytes(Bytes::copy_from_slice(bb.finish_slice())).expect("b3");
        let rejected = (0..50u32)
            .filter(|i| !b3.hash_may_contain_user_key(format!("b1-{i:04}").as_bytes()))
            .count();
        assert!(rejected >= 15, "rejected={rejected}");
        assert!(b3.hash_may_contain_user_key(b"b3-0005"));
        let mut it = b3.iter(true, None);
        it.seek_to_first();
        assert!(it.valid());
        assert_eq!(extract_user_key(it.key()), b"b3-0000");
        assert_eq!(it.value(), b"v3");
    }
}
