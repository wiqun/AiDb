//! 前缀压缩 `DataBlock` / `IndexBlock`, 可选块内 Hash Index 与最短分隔键计算.

use std::cmp::Ordering;

use bytes::Bytes;

use crate::common::{
    Error, InternalIterator, Result, SequenceNumber, compare_internal_key, decode_varint32,
    extract_sequence, extract_user_key, extract_value_type,
};
pub(crate) use crate::sstable::block_builder::find_shortest_separator_into;
pub use crate::sstable::block_builder::{
    BlockBuilder, find_short_successor, find_shortest_separator,
};
use crate::sstable::block_builder::{
    COLLISION_BUCKET, EMPTY_BUCKET, HASH_INDEX_BIT, hash_user_key_bucket,
};
use crate::sstable::block_scratch::KeyScratch;
use crate::sstable::format::BlockHandle;

/// 块内 Hash Index 单次探测结果.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HashProbe {
    Empty,
    Restart(usize),
    Collision,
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
    single_entry_restarts: bool,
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
            single_entry_restarts: false,
        })
    }

    /// 解析已知重启间隔的块 (IndexBlock 固定 `restart_interval = 1` 时启用单条目重启直查).
    pub(crate) fn from_bytes_with_restart_interval(
        data: Bytes,
        restart_interval: usize,
    ) -> Result<Self> {
        let mut block = Self::from_bytes(data)?;
        block.single_entry_restarts = restart_interval == 1;
        Ok(block)
    }

    pub fn data_end(&self) -> usize {
        self.hash_index
            .as_ref()
            .map_or(self.restarts_offset, |h| h.offset)
    }

    pub fn num_restarts(&self) -> usize {
        self.num_restarts
    }

    /// 单次哈希探测 `user_key` 在块内 Hash Index 中的状态.
    #[inline]
    pub(crate) fn probe_hash_restart(&self, user_key: &[u8]) -> HashProbe {
        let Some(ref h) = self.hash_index else {
            return HashProbe::Collision;
        };
        let b = hash_user_key_bucket(user_key, h.num_buckets);
        let val = self.data[h.offset + b];
        if val == EMPTY_BUCKET {
            HashProbe::Empty
        } else if val != COLLISION_BUCKET && (val as usize) < self.num_restarts {
            HashProbe::Restart(val as usize)
        } else {
            HashProbe::Collision
        }
    }

    /// 若存在块内 Hash Index 且桶为 `EMPTY_BUCKET`, 可直接确认 `user_key` 必不在本块中.
    pub fn hash_may_contain_user_key(&self, user_key: &[u8]) -> bool {
        !matches!(self.probe_hash_restart(user_key), HashProbe::Empty)
    }

    fn hash_lookup_restart(&self, user_key: &[u8]) -> Option<usize> {
        match self.probe_hash_restart(user_key) {
            HashProbe::Restart(idx) => Some(idx),
            HashProbe::Empty | HashProbe::Collision => None,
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

    /// 零栈编码内部键点查: 以 `(user_key, packed)` 定位首个 `>=` 键并调用 `on_match`.
    pub(crate) fn seek_internal_point_parts<R>(
        &self,
        user_key: &[u8],
        packed: u64,
        global_seqno: Option<SequenceNumber>,
        on_match: impl FnOnce(&[u8], Bytes) -> Result<R>,
    ) -> Result<Option<R>> {
        let data_end = self.data_end();
        if self.num_restarts == 0 || data_end == 0 {
            return Ok(None);
        }
        let start_restart = match self.probe_hash_restart(user_key) {
            HashProbe::Empty => return Ok(None),
            HashProbe::Restart(hint)
                if self.compare_restart_parts(hint, user_key, packed, global_seqno)?
                    != Ordering::Greater =>
            {
                hint
            }
            _ => self.binary_search_restart_parts(user_key, packed, global_seqno)?,
        };
        let mut offset = self.restart_offset(start_restart)?;
        let mut scratch = KeyScratch::new();
        while offset < data_end {
            let (shared, non_shared, val_len, header_len) =
                decode_entry_header(&self.data[offset..data_end])?;
            if shared > scratch.len() || offset + header_len + non_shared + val_len > data_end {
                return Err(Error::Corruption("corrupted block entry length".into()));
            }
            let key_start = offset + header_len;
            let val_start = key_start + non_shared;
            let val_end = val_start + val_len;
            if shared == 0 && global_seqno.is_none() {
                let raw_key = &self.data[key_start..val_start];
                if compare_raw_internal_to_parts(raw_key, user_key, packed, None) != Ordering::Less
                {
                    return on_match(raw_key, self.data.slice(val_start..val_end)).map(Some);
                }
                scratch.truncate(0);
                scratch.extend_from_slice(raw_key);
            } else {
                scratch.truncate(shared);
                scratch.extend_from_slice(&self.data[key_start..val_start]);
                apply_global_seqno_slice(scratch.as_mut_slice(), global_seqno);
                if compare_raw_internal_to_parts(scratch.as_slice(), user_key, packed, None)
                    != Ordering::Less
                {
                    return on_match(scratch.as_slice(), self.data.slice(val_start..val_end))
                        .map(Some);
                }
            }
            offset = val_end;
        }
        Ok(None)
    }

    /// 零 `KeyScratch`/零 `Bytes::slice` 索引块点查, 直接从 `&[u8]` 解码 `BlockHandle`.
    pub(crate) fn find_index_handle_parts(
        &self,
        user_key: &[u8],
        packed: u64,
    ) -> Result<Option<BlockHandle>> {
        let data_end = self.data_end();
        if self.num_restarts == 0 || data_end == 0 {
            return Ok(None);
        }
        if self.single_entry_restarts {
            let mut left = 0usize;
            let mut right = self.num_restarts;
            while left < right {
                let mid = left + (right - left) / 2;
                if self.compare_restart_parts(mid, user_key, packed, None)? == Ordering::Less {
                    left = mid + 1;
                } else {
                    right = mid;
                }
            }
            if left >= self.num_restarts {
                return Ok(None);
            }
            let offset = self.restart_offset(left)?;
            let (shared, non_shared, val_len, header_len) =
                decode_entry_header(&self.data[offset..data_end])?;
            if shared != 0 || offset + header_len + non_shared + val_len > data_end {
                return Err(Error::Corruption("corrupted index entry".into()));
            }
            let val_start = offset + header_len + non_shared;
            let val_end = val_start + val_len;
            return Ok(Some(
                BlockHandle::decode_from(&self.data[val_start..val_end])?.0,
            ));
        }
        let left = self.binary_search_restart_parts(user_key, packed, None)?;

        let mut offset = self.restart_offset(left)?;
        let mut scratch = KeyScratch::new();
        while offset < data_end {
            let (shared, non_shared, val_len, header_len) =
                decode_entry_header(&self.data[offset..data_end])?;
            if shared > scratch.len() || offset + header_len + non_shared + val_len > data_end {
                return Err(Error::Corruption("corrupted index entry length".into()));
            }
            let key_start = offset + header_len;
            let val_start = key_start + non_shared;
            let val_end = val_start + val_len;
            let cmp = if shared == 0 {
                let raw_key = &self.data[key_start..val_start];
                let c = compare_raw_internal_to_parts(raw_key, user_key, packed, None);
                if c != Ordering::Less {
                    return Ok(Some(
                        BlockHandle::decode_from(&self.data[val_start..val_end])?.0,
                    ));
                }
                scratch.truncate(0);
                scratch.extend_from_slice(raw_key);
                c
            } else {
                scratch.truncate(shared);
                scratch.extend_from_slice(&self.data[key_start..val_start]);
                compare_raw_internal_to_parts(scratch.as_slice(), user_key, packed, None)
            };
            if cmp != Ordering::Less {
                return Ok(Some(
                    BlockHandle::decode_from(&self.data[val_start..val_end])?.0,
                ));
            }
            offset = val_end;
        }
        Ok(None)
    }

    fn binary_search_restart_parts(
        &self,
        user_key: &[u8],
        packed: u64,
        global_seqno: Option<SequenceNumber>,
    ) -> Result<usize> {
        let mut left = 0usize;
        let mut right = self.num_restarts.saturating_sub(1);
        while left < right {
            let mid = (left + right).div_ceil(2);
            if self.compare_restart_parts(mid, user_key, packed, global_seqno)? == Ordering::Less {
                left = mid;
            } else {
                right = mid - 1;
            }
        }
        Ok(left)
    }

    fn compare_restart_parts(
        &self,
        index: usize,
        user_key: &[u8],
        packed: u64,
        global_seqno: Option<SequenceNumber>,
    ) -> Result<Ordering> {
        let offset = self.restart_offset(index)?;
        let slice = &self.data[offset..self.data_end()];
        // 快路径: 重启点 shared 必为 0, 且短键/短值头各占 1B (< 0x80), 跳过 3 次 varint 解码.
        let (key_start, key_end) =
            if slice.len() >= 3 && slice[0] == 0 && slice[1] < 0x80 && slice[2] < 0x80 {
                let ks = offset + 3;
                (ks, ks + slice[1] as usize)
            } else {
                let (shared, n1) = decode_varint32(slice)?;
                let (non_shared, n2) = decode_varint32(&slice[n1..])?;
                let (_, n3) = decode_varint32(&slice[n1 + n2..])?;
                if shared != 0 {
                    return Err(Error::Corruption("non-zero shared at restart point".into()));
                }
                let ks = offset + n1 + n2 + n3;
                (ks, ks + non_shared as usize)
            };
        if key_end > self.data_end() {
            return Err(Error::Corruption("restart key exceeds data_end".into()));
        }
        Ok(compare_raw_internal_to_parts(
            &self.data[key_start..key_end],
            user_key,
            packed,
            global_seqno,
        ))
    }
}

#[inline(always)]
fn decode_entry_header(slice: &[u8]) -> Result<(usize, usize, usize, usize)> {
    if slice.len() >= 3 && slice[0] < 0x80 && slice[1] < 0x80 && slice[2] < 0x80 {
        return Ok((slice[0] as usize, slice[1] as usize, slice[2] as usize, 3));
    }
    let (shared, n1) = decode_varint32(slice)?;
    let (non_shared, n2) = decode_varint32(&slice[n1..])?;
    let (val_len, n3) = decode_varint32(&slice[n1 + n2..])?;
    Ok((
        shared as usize,
        non_shared as usize,
        val_len as usize,
        n1 + n2 + n3,
    ))
}

#[inline]
fn compare_raw_internal_to_parts(
    raw: &[u8],
    target_user: &[u8],
    target_packed: u64,
    global_seqno: Option<SequenceNumber>,
) -> Ordering {
    if raw.len() >= 8 {
        let split = raw.len() - 8;
        return match raw[..split].cmp(target_user) {
            Ordering::Equal => {
                let Ok(tail) = <[u8; 8]>::try_from(&raw[split..]) else {
                    return Ordering::Equal;
                };
                let mut rp = u64::from_be_bytes(tail);
                if let Some(gseq) = global_seqno
                    && ((!rp) >> 8) == 0
                {
                    rp = (!(gseq << 8) & !0xff) | (rp & 0xff);
                }
                rp.cmp(&target_packed)
            }
            other => other,
        };
    }
    match raw.cmp(target_user) {
        Ordering::Equal => 0u64.cmp(&target_packed),
        other => other,
    }
}

#[inline]
fn apply_global_seqno_slice(key: &mut [u8], global_seqno: Option<SequenceNumber>) {
    let Some(gseq) = global_seqno else {
        return;
    };
    if key.len() < 8 {
        return;
    }
    if let (Ok(seq), Ok(vtype)) = (extract_sequence(key), extract_value_type(key))
        && seq == 0
    {
        let tail_start = key.len() - 8;
        let packed = (!(gseq << 8) & !0xff) | u64::from(vtype as u8);
        key[tail_start..].copy_from_slice(&packed.to_be_bytes());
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

impl Clone for BlockIterator {
    fn clone(&self) -> Self {
        Self {
            block: self.block.clone(),
            is_internal: self.is_internal,
            global_seqno: self.global_seqno,
            current_offset: self.current_offset,
            restart_index: self.restart_index,
            key: self.key.clone(),
            value_start: self.value_start,
            value_end: self.value_end,
            err: self.err.as_ref().map(Error::clone_error),
        }
    }
}

impl BlockIterator {
    pub(crate) fn reset(
        &mut self,
        block: Block,
        is_internal: bool,
        global_seqno: Option<SequenceNumber>,
    ) {
        self.block = block;
        self.is_internal = is_internal;
        self.global_seqno = global_seqno;
        self.err = None;
        self.invalidate();
    }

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
        let (shared, non_shared, val_len, header_len) =
            decode_entry_header(&self.block.data[offset..data_end])?;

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
        if self.block.num_restarts == 0 || original == 0 {
            self.invalidate();
            return;
        }
        let first_off = match self.block.restart_offset(0) {
            Ok(off) => off,
            Err(e) => {
                self.set_error(e);
                return;
            }
        };
        if first_off >= original {
            self.invalidate();
            return;
        }
        let mut left = 0usize;
        let mut right = self.block.num_restarts - 1;
        while left < right {
            let mid = (left + right).div_ceil(2);
            match self.block.restart_offset(mid) {
                Ok(off) if off < original => left = mid,
                Ok(_) => right = mid - 1,
                Err(e) => {
                    self.set_error(e);
                    return;
                }
            }
        }
        self.restart_index = left;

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
            Some(e) => Err(e.clone_error()),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;
