//! 前缀压缩 `DataBlock` / `IndexBlock`, 可选块内 Hash Index 与最短分隔键计算.

use std::cmp::Ordering;

use bytes::Bytes;

use crate::common::{
    Error, InternalIterator, MAX_SEQUENCE, Result, SequenceNumber, ValueType, compare_internal_key,
    decode_varint32, encode_internal_key, encode_varint32, extract_sequence, extract_user_key,
    extract_value_type,
};
use crate::sstable::format::clone_error;

const HASH_INDEX_BIT: u32 = 1 << 31;
const EMPTY_BUCKET: u8 = 254;
const COLLISION_BUCKET: u8 = 255;
const MAX_HASH_RESTARTS: usize = 253;

/// 前缀压缩有序块构建器 (可用于 `DataBlock`, `IndexBlock` 与 `MetaIndexBlock`).
pub struct BlockBuilder {
    restart_interval: usize,
    enable_hash_index: bool,
    buffer: Vec<u8>,
    restarts: Vec<u32>,
    counter: usize,
    last_key: Vec<u8>,
    bucket_owners: Vec<BucketState>,
    hash_disabled: bool,
}

#[derive(Clone)]
enum BucketState {
    Empty,
    Single { user_key: Vec<u8>, restart_idx: u8 },
    Collision,
}

impl BlockBuilder {
    pub fn new(restart_interval: usize, enable_hash_index: bool) -> Self {
        let interval = restart_interval.max(1);
        let bucket_owners = if enable_hash_index {
            vec![BucketState::Empty; 251]
        } else {
            Vec::new()
        };
        Self {
            restart_interval: interval,
            enable_hash_index,
            buffer: Vec::with_capacity(4096),
            restarts: vec![0],
            counter: 0,
            last_key: Vec::new(),
            bucket_owners,
            hash_disabled: !enable_hash_index,
        }
    }

    /// 估算当前已累积块的字节占用.
    pub fn estimated_size(&self) -> usize {
        self.buffer.len() + self.restarts.len() * 4 + 4
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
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
            self.bucket_owners.clear();
            return;
        }
        let restart_idx = (self.restarts.len() - 1) as u8;
        let bucket = hash_user_key_bucket(user_key, self.bucket_owners.len());
        match &self.bucket_owners[bucket] {
            BucketState::Empty => {
                self.bucket_owners[bucket] = BucketState::Single {
                    user_key: user_key.to_vec(),
                    restart_idx,
                };
            }
            BucketState::Single {
                user_key: existing, ..
            } => {
                if existing.as_slice() != user_key {
                    self.bucket_owners[bucket] = BucketState::Collision;
                }
            }
            BucketState::Collision => {}
        }
    }

    /// 结束当前块构建并输出序列化字节.
    pub fn finish(mut self) -> Vec<u8> {
        let use_hash = self.enable_hash_index
            && !self.hash_disabled
            && !self.buffer.is_empty()
            && self.restarts.len() <= MAX_HASH_RESTARTS;

        if use_hash {
            let buckets = build_hash_buckets(&self.bucket_owners, self.restarts.len());
            self.buffer.extend_from_slice(&buckets);
            self.buffer.push(buckets.len() as u8);
        }

        for &r in &self.restarts {
            self.buffer.extend_from_slice(&r.to_le_bytes());
        }
        let mut flags = self.restarts.len() as u32;
        if use_hash {
            flags |= HASH_INDEX_BIT;
        }
        self.buffer.extend_from_slice(&flags.to_le_bytes());
        self.buffer
    }
}

fn build_hash_buckets(bucket_owners: &[BucketState], num_restarts: usize) -> Vec<u8> {
    let num_buckets = compute_bucket_count(num_restarts);
    let has_collision = bucket_owners
        .iter()
        .any(|s| matches!(s, BucketState::Collision));
    if num_buckets == bucket_owners.len() || has_collision {
        return bucket_owners
            .iter()
            .map(|s| match s {
                BucketState::Empty => EMPTY_BUCKET,
                BucketState::Single { restart_idx, .. } => *restart_idx,
                BucketState::Collision => COLLISION_BUCKET,
            })
            .collect();
    }
    let mut buckets = vec![EMPTY_BUCKET; num_buckets];
    let mut seen: Vec<Option<&[u8]>> = vec![None; num_buckets];
    for state in bucket_owners {
        if let BucketState::Single {
            user_key,
            restart_idx,
        } = state
        {
            let b = hash_user_key_bucket(user_key, num_buckets);
            if buckets[b] == EMPTY_BUCKET {
                buckets[b] = *restart_idx;
                seen[b] = Some(user_key.as_slice());
            } else if seen[b] != Some(user_key.as_slice()) {
                buckets[b] = COLLISION_BUCKET;
            }
        }
    }
    buckets
}

fn compute_bucket_count(num_restarts: usize) -> usize {
    if num_restarts <= 8 {
        17
    } else if num_restarts <= 32 {
        61
    } else if num_restarts <= 96 {
        127
    } else {
        251
    }
}

#[inline]
fn hash_user_key_bucket(user_key: &[u8], num_buckets: usize) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in user_key {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h as usize) % num_buckets
}

#[derive(Debug, Clone)]
struct HashIndexView {
    offset: usize,
    num_buckets: usize,
}

/// 已解码的前缀压缩块视图 (支持并发只读迭代).
#[derive(Debug, Clone)]
pub struct Block {
    data: Bytes,
    restarts_offset: usize,
    num_restarts: usize,
    hash_index: Option<HashIndexView>,
}

impl Block {
    /// 解析块字节并校验内部偏移与标志位合法性.
    pub fn from_bytes(data: Bytes) -> Result<Self> {
        if data.len() < 4 {
            return Err(Error::Corruption("block shorter than 4 bytes".into()));
        }
        let tail_start = data.len() - 4;
        let flags_bytes: [u8; 4] = data[tail_start..]
            .try_into()
            .map_err(|_| Error::Corruption("block trailer flags slice error".into()))?;
        let flags = u32::from_le_bytes(flags_bytes);
        let has_hash = (flags & HASH_INDEX_BIT) != 0;
        let num_restarts = (flags & !HASH_INDEX_BIT) as usize;

        let restarts_bytes = num_restarts
            .checked_mul(4)
            .ok_or_else(|| Error::Corruption("restarts size overflow".into()))?;
        let restarts_offset = tail_start
            .checked_sub(restarts_bytes)
            .ok_or_else(|| Error::Corruption("restarts offset out of range".into()))?;

        let hash_index = if has_hash {
            if restarts_offset < 1 {
                return Err(Error::Corruption("missing hash index bucket count".into()));
            }
            let num_buckets = data[restarts_offset - 1] as usize;
            if num_buckets == 0 || restarts_offset < 1 + num_buckets {
                return Err(Error::Corruption("invalid hash index bucket table".into()));
            }
            Some(HashIndexView {
                offset: restarts_offset - 1 - num_buckets,
                num_buckets,
            })
        } else {
            None
        };

        Ok(Self {
            data,
            restarts_offset,
            num_restarts,
            hash_index,
        })
    }

    pub fn data_end(&self) -> usize {
        self.hash_index
            .as_ref()
            .map_or(self.restarts_offset, |h| h.offset)
    }

    pub fn num_restarts(&self) -> usize {
        self.num_restarts
    }

    /// 若存在块内 Hash Index 且桶为 `EMPTY_BUCKET`, 可直接确认 `user_key` 必不在本块中.
    pub fn hash_may_contain_user_key(&self, user_key: &[u8]) -> bool {
        let Some(ref h) = self.hash_index else {
            return true;
        };
        let b = hash_user_key_bucket(user_key, h.num_buckets);
        self.data[h.offset + b] != EMPTY_BUCKET
    }

    fn hash_lookup_restart(&self, user_key: &[u8]) -> Option<usize> {
        let h = self.hash_index.as_ref()?;
        let b = hash_user_key_bucket(user_key, h.num_buckets);
        let val = self.data[h.offset + b];
        if val < MAX_HASH_RESTARTS as u8 {
            let idx = val as usize;
            (idx < self.num_restarts).then_some(idx)
        } else {
            None
        }
    }

    fn restart_offset(&self, index: usize) -> Result<usize> {
        let pos = self.restarts_offset + index * 4;
        let bytes: [u8; 4] = self.data[pos..pos + 4]
            .try_into()
            .map_err(|_| Error::Corruption("restart offset slice error".into()))?;
        let off = u32::from_le_bytes(bytes) as usize;
        if off > self.data_end() {
            return Err(Error::Corruption("restart offset exceeds data_end".into()));
        }
        Ok(off)
    }

    /// 创建块内双向迭代器 (`is_internal = true` 时按 `compare_internal_key` 排序并应用 `global_seqno`).
    pub fn iter(&self, is_internal: bool, global_seqno: Option<SequenceNumber>) -> BlockIterator {
        BlockIterator {
            block: self.clone(),
            is_internal,
            global_seqno,
            current_offset: self.data_end(),
            restart_index: self.num_restarts,
            key: Vec::new(),
            value_start: 0,
            value_end: 0,
            err: None,
        }
    }
}

/// 拥有 `Block` 句柄的 `'static` 双向块迭代器.
pub struct BlockIterator {
    block: Block,
    is_internal: bool,
    global_seqno: Option<SequenceNumber>,
    current_offset: usize,
    restart_index: usize,
    key: Vec<u8>,
    value_start: usize,
    value_end: usize,
    err: Option<Error>,
}

impl BlockIterator {
    fn compare_keys(&self, a: &[u8], b: &[u8]) -> Ordering {
        if self.is_internal {
            compare_internal_key(a, b)
        } else {
            a.cmp(b)
        }
    }

    fn invalidate(&mut self) {
        self.current_offset = self.block.data_end();
        self.restart_index = self.block.num_restarts;
        self.key.clear();
        self.value_start = 0;
        self.value_end = 0;
    }

    fn set_error(&mut self, err: Error) {
        self.err = Some(err);
        self.invalidate();
    }

    fn parse_next_entry(&mut self) -> Result<bool> {
        let data_end = self.block.data_end();
        if self.current_offset >= data_end {
            self.invalidate();
            return Ok(false);
        }

        let offset = self.current_offset;
        let slice = &self.block.data[offset..data_end];
        let (shared, n1) = decode_varint32(slice)?;
        let (non_shared, n2) = decode_varint32(&slice[n1..])?;
        let (val_len, n3) = decode_varint32(&slice[n1 + n2..])?;

        let shared = shared as usize;
        let non_shared = non_shared as usize;
        let val_len = val_len as usize;
        let header_len = n1 + n2 + n3;

        if shared > self.key.len() || offset + header_len + non_shared + val_len > data_end {
            return Err(Error::Corruption("corrupted block entry length".into()));
        }

        let key_delta_start = offset + header_len;
        let val_start = key_delta_start + non_shared;
        let val_end = val_start + val_len;

        self.key.truncate(shared);
        self.key
            .extend_from_slice(&self.block.data[key_delta_start..val_start]);
        self.apply_global_seqno_to_key();
        self.value_start = val_start;
        self.value_end = val_end;

        while self.restart_index + 1 < self.block.num_restarts {
            if self.block.restart_offset(self.restart_index + 1)? <= offset {
                self.restart_index += 1;
            } else {
                break;
            }
        }
        Ok(true)
    }

    fn apply_global_seqno_to_key(&mut self) {
        if !self.is_internal {
            return;
        }
        let Some(gseq) = self.global_seqno else {
            return;
        };
        if self.key.len() < 8 {
            return;
        }
        if let (Ok(seq), Ok(vtype)) = (extract_sequence(&self.key), extract_value_type(&self.key))
            && seq == 0
        {
            let tail_start = self.key.len() - 8;
            let packed = (!(gseq << 8) & !0xff) | u64::from(vtype as u8);
            self.key[tail_start..].copy_from_slice(&packed.to_be_bytes());
        }
    }

    fn seek_to_restart_point(&mut self, index: usize) -> Result<()> {
        self.key.clear();
        self.restart_index = index;
        self.current_offset = self.block.restart_offset(index)?;
        Ok(())
    }

    fn compare_restart_key(&self, index: usize, target: &[u8]) -> Result<Ordering> {
        let offset = self.block.restart_offset(index)?;
        let slice = &self.block.data[offset..self.block.data_end()];
        let (shared, n1) = decode_varint32(slice)?;
        let (non_shared, n2) = decode_varint32(&slice[n1..])?;
        let (_, n3) = decode_varint32(&slice[n1 + n2..])?;
        if shared != 0 {
            return Err(Error::Corruption("non-zero shared at restart point".into()));
        }
        let key_start = offset + n1 + n2 + n3;
        let key_end = key_start + non_shared as usize;
        if key_end > self.block.data_end() {
            return Err(Error::Corruption("restart key exceeds data_end".into()));
        }
        let raw = &self.block.data[key_start..key_end];
        if self.is_internal
            && let Some(gseq) = self.global_seqno
            && raw.len() >= 8
            && let (Ok(0), Ok(vtype)) = (extract_sequence(raw), extract_value_type(raw))
        {
            let packed = (!(gseq << 8) & !0xff) | u64::from(vtype as u8);
            if raw.len() <= 256 {
                let mut buf = [0u8; 256];
                buf[..raw.len()].copy_from_slice(raw);
                buf[raw.len() - 8..raw.len()].copy_from_slice(&packed.to_be_bytes());
                return Ok(self.compare_keys(&buf[..raw.len()], target));
            }
            let mut k = raw.to_vec();
            k[raw.len() - 8..].copy_from_slice(&packed.to_be_bytes());
            return Ok(self.compare_keys(&k, target));
        }
        Ok(self.compare_keys(raw, target))
    }

    fn seek_restart_index_for(&self, target: &[u8]) -> Result<usize> {
        let mut left = 0usize;
        let mut right = self.block.num_restarts.saturating_sub(1);
        while left < right {
            let mid = (left + right).div_ceil(2);
            if self.compare_restart_key(mid, target)? == Ordering::Less {
                left = mid;
            } else {
                right = mid - 1;
            }
        }
        Ok(left)
    }

    #[inline]
    pub(crate) fn value_bytes(&self) -> Bytes {
        self.block.data.slice(self.value_start..self.value_end)
    }
}

impl InternalIterator for BlockIterator {
    fn valid(&self) -> bool {
        self.err.is_none() && self.current_offset < self.block.data_end()
    }

    fn seek_to_first(&mut self) {
        if self.block.num_restarts == 0 || self.block.data_end() == 0 {
            self.invalidate();
            return;
        }
        if let Err(e) = self
            .seek_to_restart_point(0)
            .and_then(|()| self.parse_next_entry().map(|_| ()))
        {
            self.set_error(e);
        }
    }

    fn seek_to_last(&mut self) {
        if self.block.num_restarts == 0 || self.block.data_end() == 0 {
            self.invalidate();
            return;
        }
        let last_restart = self.block.num_restarts - 1;
        if let Err(e) = self
            .seek_to_restart_point(last_restart)
            .and_then(|()| self.parse_next_entry())
        {
            self.set_error(e);
            return;
        }
        while self.value_end < self.block.data_end() {
            self.current_offset = self.value_end;
            if let Err(e) = self.parse_next_entry() {
                self.set_error(e);
                return;
            }
        }
    }

    fn seek(&mut self, target: &[u8]) {
        if self.block.num_restarts == 0 || self.block.data_end() == 0 {
            self.invalidate();
            return;
        }
        let start_restart = if self.is_internal
            && let Some(hint) = self.block.hash_lookup_restart(extract_user_key(target))
        {
            match self.compare_restart_key(hint, target) {
                Ok(ord) if ord != Ordering::Greater => hint,
                Ok(_) => match self.seek_restart_index_for(target) {
                    Ok(idx) => idx,
                    Err(e) => {
                        self.set_error(e);
                        return;
                    }
                },
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        } else {
            match self.seek_restart_index_for(target) {
                Ok(idx) => idx,
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        };

        if let Err(e) = self.seek_to_restart_point(start_restart) {
            self.set_error(e);
            return;
        }
        loop {
            match self.parse_next_entry() {
                Ok(false) => return,
                Ok(true) => {
                    if self.compare_keys(&self.key, target) != Ordering::Less {
                        return;
                    }
                    self.current_offset = self.value_end;
                }
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        }
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.seek(target);
        if !self.valid() {
            self.seek_to_last();
        } else if self.compare_keys(&self.key, target) == Ordering::Greater {
            self.prev();
        }
    }

    fn next(&mut self) {
        if !self.valid() {
            return;
        }
        self.current_offset = self.value_end;
        if let Err(e) = self.parse_next_entry() {
            self.set_error(e);
        }
    }

    fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        let original = self.current_offset;
        while match self.block.restart_offset(self.restart_index) {
            Ok(off) => off >= original,
            Err(e) => {
                self.set_error(e);
                return;
            }
        } {
            if self.restart_index == 0 {
                self.invalidate();
                return;
            }
            self.restart_index -= 1;
        }

        if let Err(e) = self
            .seek_to_restart_point(self.restart_index)
            .and_then(|()| self.parse_next_entry())
        {
            self.set_error(e);
            return;
        }
        while self.value_end < original {
            self.current_offset = self.value_end;
            if let Err(e) = self.parse_next_entry() {
                self.set_error(e);
                return;
            }
        }
    }

    fn key(&self) -> &[u8] {
        &self.key
    }

    fn value(&self) -> &[u8] {
        &self.block.data[self.value_start..self.value_end]
    }

    fn status(&self) -> Result<()> {
        match &self.err {
            Some(e) => Err(clone_error(e)),
            None => Ok(()),
        }
    }
}

/// 构造满足 `start <= sep < limit` 的最短 `InternalKey` 分隔键.
pub fn find_shortest_separator(start: &[u8], limit: &[u8]) -> Vec<u8> {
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
            let mut sep_user = start_user[..=diff_idx].to_vec();
            sep_user[diff_idx] += 1;
            let cand = encode_internal_key(&sep_user, MAX_SEQUENCE, ValueType::Put);
            if compare_internal_key(start, &cand) != Ordering::Greater
                && compare_internal_key(&cand, limit) == Ordering::Less
            {
                return cand;
            }
        }
    }
    start.to_vec()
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
    use super::*;

    #[test]
    fn data_block_prefix_compression_and_seek() {
        let mut entries = Vec::new();
        for i in 0..64u32 {
            let k = encode_internal_key(
                format!("user:prefix:{i:04}").as_bytes(),
                100 - u64::from(i),
                ValueType::Put,
            );
            let v = format!("val-{i}").into_bytes();
            entries.push((k, v));
        }

        for interval in [4usize, 16usize] {
            let mut builder = BlockBuilder::new(interval, false);
            for (k, v) in &entries {
                builder.add(k, v);
            }
            let block = Block::from_bytes(Bytes::from(builder.finish())).expect("parse block");
            let mut iter = block.iter(true, None);

            iter.seek_to_first();
            for (k, v) in &entries {
                assert!(iter.valid());
                assert_eq!(iter.key(), k.as_slice());
                assert_eq!(iter.value(), v.as_slice());
                iter.next();
            }
            assert!(!iter.valid());

            iter.seek_to_last();
            for (k, v) in entries.iter().rev() {
                assert!(iter.valid());
                assert_eq!(iter.key(), k.as_slice());
                assert_eq!(iter.value(), v.as_slice());
                iter.prev();
            }
            assert!(!iter.valid());

            let target = encode_internal_key(b"user:prefix:0025", 999, ValueType::Put);
            iter.seek(&target);
            assert!(iter.valid());
            assert_eq!(iter.key(), entries[25].0.as_slice());
            assert!(iter.status().is_ok());
        }
    }

    #[test]
    fn data_block_hash_index_multi_version_and_collision() {
        // 1. 同一 user_key 多版本跨 restart
        let mut builder = BlockBuilder::new(2, true);
        let mut entries = Vec::new();
        for seq in (1..=6u64).rev() {
            let k = encode_internal_key(b"hot-key", seq, ValueType::Put);
            let v = format!("v-{seq}").into_bytes();
            builder.add(&k, &v);
            entries.push((k, v));
        }
        let extra = encode_internal_key(b"next-key", 1, ValueType::Put);
        builder.add(&extra, b"extra");
        entries.push((extra, b"extra".to_vec()));

        let block = Block::from_bytes(Bytes::from(builder.finish())).expect("parse hash block");
        assert!(block.hash_index.is_some());
        assert!(!block.hash_may_contain_user_key(b"absent-key"));
        assert!(block.hash_may_contain_user_key(b"hot-key"));

        let mut iter = block.iter(true, None);
        let target_v2 = encode_internal_key(b"hot-key", 2, ValueType::Put);
        iter.seek(&target_v2);
        assert!(iter.valid());
        assert_eq!(iter.key(), entries[4].0.as_slice());
        assert_eq!(iter.value(), b"v-2");

        // 2. 超过 253 个 restarts 自动禁用 Hash Index
        let mut big = BlockBuilder::new(1, true);
        for i in 0..300u32 {
            let k = encode_internal_key(format!("k-{i:04}").as_bytes(), 1, ValueType::Put);
            big.add(&k, b"v");
        }
        let big_block = Block::from_bytes(Bytes::from(big.finish())).expect("parse big block");
        assert!(big_block.hash_index.is_none());
        assert_eq!(big_block.num_restarts(), 300);
        let mut big_iter = big_block.iter(true, None);
        let t = encode_internal_key(b"k-0280", 1, ValueType::Put);
        big_iter.seek(&t);
        assert!(big_iter.valid());
        assert_eq!(extract_user_key(big_iter.key()), b"k-0280");
    }

    #[test]
    fn shortest_separator_preserves_order() {
        let a = encode_internal_key(b"abcdef", 10, ValueType::Put);
        let b = encode_internal_key(b"abczzz", 5, ValueType::Put);
        let sep = find_shortest_separator(&a, &b);
        assert!(compare_internal_key(&a, &sep) != Ordering::Greater);
        assert!(compare_internal_key(&sep, &b) == Ordering::Less);
        assert!(extract_user_key(&sep).len() < extract_user_key(&a).len());

        let succ = find_short_successor(&a);
        assert!(compare_internal_key(&a, &succ) == Ordering::Less);
    }
}
