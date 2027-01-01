//! 并发无锁跳表 `MemTable`, 零拷贝冻结视图 `ImmutableMemTable` 与多版本点查 `MemLookup`.

use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use crossbeam_skiplist::SkipMap;
use parking_lot::RwLock;

use crate::common::{
    Error, FragmentedRangeTombstones, RangeTombstone, Result, SequenceNumber, ValueType,
    check_sequence, range_covers,
};
use crate::memtable::bloom::MemTableBloom;
use crate::memtable::iterator::MemTableIterator;
use crate::memtable::mem_key::{MemKey, MemKeyLike, MemKeyLookupParts};

/// 跳表单个节点开销估算 (指针 + 节点头近似值).
const SKIPLIST_NODE_OVERHEAD: usize = 64;

/// 内存表点查多版本语义结果 (`PointLookup` 别名, `operands` 按写入时间从旧到新排列).
pub type MemLookup = crate::common::PointLookup;

/// 内存表运行统计快照.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemTableStats {
    pub entry_count: u64,
    pub range_tombstone_count: u64,
    pub approximate_memory_bytes: usize,
    pub min_seq: SequenceNumber,
    pub max_seq: SequenceNumber,
}

fn bloom_word_count(ratio: f64, write_buffer_size: usize) -> Option<usize> {
    if !ratio.is_finite() || ratio <= 0.0 || write_buffer_size == 0 {
        return None;
    }
    let bytes = ((write_buffer_size as f64) * ratio).ceil() as usize;
    Some(bytes.max(8).div_ceil(8))
}

struct MemTableCore {
    id: u64,
    log_number: u64,
    map: Arc<SkipMap<MemKey, Bytes>>,
    bloom_words: Option<usize>,
    bloom: OnceLock<MemTableBloom>,
    bloom_accounted: AtomicBool,
    range_tombstones: RwLock<Vec<RangeTombstone>>,
    has_range_tombstones: AtomicBool,
    entry_count: AtomicU64,
    range_tombstone_count: AtomicU64,
    approx_bytes: AtomicUsize,
    min_seq: AtomicU64,
    max_seq: AtomicU64,
}

impl MemTableCore {
    fn new(id: u64, log_number: u64, bloom_ratio: f64, write_buffer_size: usize) -> Self {
        Self {
            id,
            log_number,
            map: Arc::new(SkipMap::new()),
            bloom_words: bloom_word_count(bloom_ratio, write_buffer_size),
            bloom: OnceLock::new(),
            bloom_accounted: AtomicBool::new(false),
            range_tombstones: RwLock::new(Vec::new()),
            has_range_tombstones: AtomicBool::new(false),
            entry_count: AtomicU64::new(0),
            range_tombstone_count: AtomicU64::new(0),
            approx_bytes: AtomicUsize::new(0),
            min_seq: AtomicU64::new(0),
            max_seq: AtomicU64::new(0),
        }
    }

    #[inline]
    fn bloom_for_write(&self) -> Option<(&MemTableBloom, bool)> {
        let words = self.bloom_words?;
        let bloom = self.bloom.get_or_init(|| MemTableBloom::new(words));
        let first = !self.bloom_accounted.swap(true, Ordering::AcqRel);
        Some((bloom, first))
    }

    fn note_sequence_range(&self, min_s: SequenceNumber, max_s: SequenceNumber) {
        let cur_min = self.min_seq.load(Ordering::Relaxed);
        if cur_min == 0 || min_s < cur_min {
            let _ = self
                .min_seq
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    if cur == 0 || min_s < cur {
                        Some(min_s)
                    } else {
                        None
                    }
                });
        }
        if max_s > self.max_seq.load(Ordering::Relaxed) {
            self.max_seq.fetch_max(max_s, Ordering::Relaxed);
        }
    }

    fn note_sequence(&self, seq: SequenceNumber) {
        self.note_sequence_range(seq, seq);
    }

    fn stats(&self) -> MemTableStats {
        MemTableStats {
            entry_count: self.entry_count.load(Ordering::Relaxed),
            range_tombstone_count: self.range_tombstone_count.load(Ordering::Relaxed),
            approximate_memory_bytes: self.approx_bytes.load(Ordering::Relaxed),
            min_seq: self.min_seq.load(Ordering::Relaxed),
            max_seq: self.max_seq.load(Ordering::Relaxed),
        }
    }

    fn lookup(
        &self,
        user_key: &[u8],
        max_seq: SequenceNumber,
        rt_max_seq: Option<u64>,
    ) -> MemLookup {
        if self.bloom_words.is_some()
            && let Some(bloom) = self.bloom.get()
            && !bloom.may_contain(user_key)
        {
            return if rt_max_seq.is_some() {
                MemLookup::Deleted
            } else {
                MemLookup::NotFound
            };
        }
        let seek = MemKeyLookupParts::new(user_key, max_seq, ValueType::Put);
        let bound: &dyn MemKeyLike = &seek;
        let mut cur = self
            .map
            .lower_bound::<dyn MemKeyLike>(Bound::Included(bound));
        let mut operands = Vec::new();
        let mut terminated_by_rt = false;

        while let Some(entry) = cur {
            let mk = entry.key();
            if mk.user_key() != user_key {
                break;
            }
            let seq = mk.sequence();
            if rt_max_seq.is_some_and(|rt| rt >= seq) {
                terminated_by_rt = true;
                break;
            }
            match ValueType::try_from(mk.value_type_raw()) {
                Ok(ValueType::Put) => {
                    return build_put_lookup(entry.value().clone(), &mut operands);
                }
                Ok(ValueType::Delete | ValueType::RangeDelete) => {
                    return build_delete_lookup(&mut operands);
                }
                Ok(ValueType::Merge) => {
                    operands.push(entry.value().clone());
                    cur = entry.next();
                }
                Err(_) => break,
            }
        }

        if !operands.is_empty() {
            operands.reverse();
            return if terminated_by_rt || rt_max_seq.is_some() {
                MemLookup::MergeWithDeletion { operands }
            } else {
                MemLookup::MergePartial { operands }
            };
        }
        if terminated_by_rt || rt_max_seq.is_some() {
            MemLookup::Deleted
        } else {
            MemLookup::NotFound
        }
    }
}

fn build_put_lookup(value: Bytes, operands: &mut Vec<Bytes>) -> MemLookup {
    if operands.is_empty() {
        MemLookup::Found(value)
    } else {
        operands.reverse();
        MemLookup::MergeWithBase {
            base: value,
            operands: std::mem::take(operands),
        }
    }
}

fn build_delete_lookup(operands: &mut Vec<Bytes>) -> MemLookup {
    if operands.is_empty() {
        MemLookup::Deleted
    } else {
        operands.reverse();
        MemLookup::MergeWithDeletion {
            operands: std::mem::take(operands),
        }
    }
}

/// 批写入单条内存操作描述.
pub enum MemBatchOp<'a> {
    Put(&'a [u8], Bytes),
    Delete(&'a [u8]),
    Merge(&'a [u8], Bytes),
    DeleteRange(&'a [u8], &'a [u8]),
}

/// 活跃并发内存表 (单 `ColumnFamily` 专属).
pub struct MemTable {
    core: Arc<MemTableCore>,
    frozen: AtomicBool,
}

impl MemTable {
    pub fn new(id: u64, log_number: u64) -> Self {
        Self::new_with_bloom(id, log_number, 0.0, 0)
    }

    /// 按 CF 配置创建内存表; `bloom_ratio` 为 0 时不分配 Bloom, 否则按 `write_buffer_size * ratio` 惰性分配.
    pub fn new_with_bloom(
        id: u64,
        log_number: u64,
        bloom_ratio: f64,
        write_buffer_size: usize,
    ) -> Self {
        Self {
            core: Arc::new(MemTableCore::new(
                id,
                log_number,
                bloom_ratio,
                write_buffer_size,
            )),
            frozen: AtomicBool::new(false),
        }
    }

    pub fn id(&self) -> u64 {
        self.core.id
    }

    pub fn log_number(&self) -> u64 {
        self.core.log_number
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::Acquire)
    }

    pub fn put(&self, key: &[u8], value: &[u8], seq: SequenceNumber) -> Result<usize> {
        self.insert_point_bytes(key, Bytes::copy_from_slice(value), seq, ValueType::Put)
    }

    pub fn put_bytes(&self, key: &[u8], value: Bytes, seq: SequenceNumber) -> Result<usize> {
        self.insert_point_bytes(key, value, seq, ValueType::Put)
    }

    pub fn delete(&self, key: &[u8], seq: SequenceNumber) -> Result<usize> {
        self.insert_point_bytes(key, Bytes::new(), seq, ValueType::Delete)
    }

    pub fn merge(&self, key: &[u8], operand: &[u8], seq: SequenceNumber) -> Result<usize> {
        self.insert_point_bytes(key, Bytes::copy_from_slice(operand), seq, ValueType::Merge)
    }

    pub fn merge_bytes(&self, key: &[u8], operand: Bytes, seq: SequenceNumber) -> Result<usize> {
        self.insert_point_bytes(key, operand, seq, ValueType::Merge)
    }

    /// 校验写入序列号窗口合法且 MemTable 未冻结.
    pub fn ensure_writable_range(
        &self,
        first_seq: SequenceNumber,
        last_seq: SequenceNumber,
    ) -> Result<()> {
        self.ensure_writable(first_seq)?;
        check_sequence(last_seq)
    }

    /// 无统计更新地向内存表插入单条操作, 返回 `(point_count, rt_count, delta_bytes)`.
    pub fn insert_unchecked_op(
        &self,
        seq: SequenceNumber,
        op: MemBatchOp<'_>,
    ) -> (u64, u64, usize) {
        match op {
            MemBatchOp::Put(k, v) => (1, 0, self.insert_point_raw(k, v, seq, ValueType::Put)),
            MemBatchOp::Delete(k) => (
                1,
                0,
                self.insert_point_raw(k, Bytes::new(), seq, ValueType::Delete),
            ),
            MemBatchOp::Merge(k, op_val) => (
                1,
                0,
                self.insert_point_raw(k, op_val, seq, ValueType::Merge),
            ),
            MemBatchOp::DeleteRange(start, end) => {
                if start >= end {
                    return (0, 0, 0);
                }
                let delta = start.len() + end.len() + SKIPLIST_NODE_OVERHEAD;
                let rt = RangeTombstone {
                    start: Bytes::copy_from_slice(start),
                    end: Bytes::copy_from_slice(end),
                    sequence: seq,
                };
                self.core.range_tombstones.write().push(rt);
                (0, 1, delta)
            }
        }
    }

    /// 整批提交聚合统计与序列号范围 (单批仅更新一次原子计数).
    pub fn commit_batch_stats(
        &self,
        point_count: u64,
        rt_count: u64,
        total_delta: usize,
        first_seq: SequenceNumber,
        last_seq: SequenceNumber,
    ) {
        if point_count > 0 {
            self.core
                .entry_count
                .fetch_add(point_count, Ordering::Relaxed);
        }
        if rt_count > 0 {
            self.core
                .has_range_tombstones
                .store(true, Ordering::Release);
            self.core
                .range_tombstone_count
                .fetch_add(rt_count, Ordering::Relaxed);
        }
        if total_delta > 0 {
            self.core
                .approx_bytes
                .fetch_add(total_delta, Ordering::Relaxed);
        }
        self.core.note_sequence_range(first_seq, last_seq);
    }

    /// 批量写入同表连续序列号操作, 整批仅做一次边界校验与原子统计聚合.
    pub fn apply_batch<'a, I>(
        &self,
        first_seq: SequenceNumber,
        op_count: usize,
        ops: I,
    ) -> Result<usize>
    where
        I: IntoIterator<Item = MemBatchOp<'a>>,
    {
        if op_count == 0 {
            return Ok(0);
        }
        let last_seq = first_seq
            .checked_add((op_count - 1) as u64)
            .ok_or_else(|| Error::InvalidState("MemTable sequence overflow".into()))?;
        self.ensure_writable_range(first_seq, last_seq)?;

        let mut point_count = 0u64;
        let mut rt_count = 0u64;
        let mut total_delta = 0usize;

        for (seq, op) in (first_seq..).zip(ops) {
            let (p, r, d) = self.insert_unchecked_op(seq, op);
            point_count += p;
            rt_count += r;
            total_delta += d;
        }

        self.commit_batch_stats(point_count, rt_count, total_delta, first_seq, last_seq);
        Ok(total_delta)
    }

    pub fn delete_range(&self, start: &[u8], end: &[u8], seq: SequenceNumber) -> Result<usize> {
        self.ensure_writable(seq)?;
        if start >= end {
            return Ok(0);
        }
        let delta = start.len() + end.len() + SKIPLIST_NODE_OVERHEAD;
        let rt = RangeTombstone {
            start: Bytes::copy_from_slice(start),
            end: Bytes::copy_from_slice(end),
            sequence: seq,
        };
        {
            let mut guard = self.core.range_tombstones.write();
            guard.push(rt);
        }
        self.core
            .has_range_tombstones
            .store(true, Ordering::Release);
        self.core
            .range_tombstone_count
            .fetch_add(1, Ordering::Relaxed);
        self.core.approx_bytes.fetch_add(delta, Ordering::Relaxed);
        self.core.note_sequence(seq);
        Ok(delta)
    }

    pub fn get(&self, user_key: &[u8], max_seq: SequenceNumber) -> MemLookup {
        let rt_max_seq = if self.core.has_range_tombstones.load(Ordering::Acquire) {
            self.core
                .range_tombstones
                .read()
                .iter()
                .filter(|r| r.sequence <= max_seq && range_covers(&r.start, &r.end, user_key))
                .map(|r| r.sequence)
                .max()
        } else {
            None
        };
        self.core.lookup(user_key, max_seq, rt_max_seq)
    }

    /// 返回活跃内存表是否包含范围墓碑 (无锁快路径).
    #[inline]
    pub fn has_range_tombstones(&self) -> bool {
        self.core.has_range_tombstones.load(Ordering::Acquire)
    }

    /// 编译并获取当前活跃内存表的原始 `RangeTombstone` 快照.
    pub fn raw_range_tombstones(&self) -> Vec<RangeTombstone> {
        self.core.range_tombstones.read().clone()
    }

    /// 零拷贝冻结当前内存表并编译范围墓碑索引.
    pub fn freeze(&self) -> ImmutableMemTable {
        self.frozen.store(true, Ordering::Release);
        let raw_rts = self.core.range_tombstones.read().clone();
        let fragmented = Arc::new(FragmentedRangeTombstones::from_tombstones(raw_rts));
        ImmutableMemTable {
            core: Arc::clone(&self.core),
            fragmented_rts: fragmented,
        }
    }

    pub fn iter(&self) -> MemTableIterator {
        MemTableIterator::new(Arc::clone(&self.core.map))
    }

    pub fn stats(&self) -> MemTableStats {
        self.core.stats()
    }

    pub fn approximate_memory_usage(&self) -> usize {
        self.core.approx_bytes.load(Ordering::Relaxed)
    }

    /// 返回当前已分配 `MemTable` Bloom 的堆内存字节数 (未启用或未写入时为 0).
    pub fn bloom_memory_bytes(&self) -> usize {
        self.core
            .bloom
            .get()
            .map_or(0, |bloom| bloom.memory_bytes())
    }

    pub fn is_empty(&self) -> bool {
        self.core.entry_count.load(Ordering::Relaxed) == 0
            && !self.core.has_range_tombstones.load(Ordering::Acquire)
    }

    fn insert_point_raw(
        &self,
        key: &[u8],
        value: Bytes,
        seq: SequenceNumber,
        vtype: ValueType,
    ) -> usize {
        let mut delta = key.len() + 8 + value.len() + SKIPLIST_NODE_OVERHEAD;
        if let Some((bloom, first)) = self.core.bloom_for_write() {
            if first {
                delta = delta.saturating_add(bloom.memory_bytes());
            }
            bloom.insert(key);
        }
        self.core
            .map
            .insert(MemKey::encode_internal(key, seq, vtype), value);
        delta
    }

    fn insert_point_bytes(
        &self,
        key: &[u8],
        value: Bytes,
        seq: SequenceNumber,
        vtype: ValueType,
    ) -> Result<usize> {
        self.ensure_writable(seq)?;
        let delta = self.insert_point_raw(key, value, seq, vtype);
        self.core.entry_count.fetch_add(1, Ordering::Relaxed);
        self.core.approx_bytes.fetch_add(delta, Ordering::Relaxed);
        self.core.note_sequence(seq);
        Ok(delta)
    }

    fn ensure_writable(&self, seq: SequenceNumber) -> Result<()> {
        if self.is_frozen() {
            return Err(Error::InvalidState("MemTable is frozen".into()));
        }
        if seq == 0 {
            return Err(Error::InvalidState("MemTable sequence must be >= 1".into()));
        }
        check_sequence(seq)
    }
}

/// 冻结后的只读不可变内存表视图.
pub struct ImmutableMemTable {
    core: Arc<MemTableCore>,
    fragmented_rts: Arc<FragmentedRangeTombstones>,
}

impl ImmutableMemTable {
    pub fn id(&self) -> u64 {
        self.core.id
    }

    pub fn log_number(&self) -> u64 {
        self.core.log_number
    }

    pub fn get(&self, user_key: &[u8], max_seq: SequenceNumber) -> MemLookup {
        let rt_max_seq = self.fragmented_rts.max_covering_seq(user_key, max_seq);
        self.core.lookup(user_key, max_seq, rt_max_seq)
    }

    pub fn iter(&self) -> MemTableIterator {
        MemTableIterator::new(Arc::clone(&self.core.map))
    }

    /// 零堆分配 $O(1)$ 步进遍历全部内存表条目 (供 Flush 热路径使用).
    pub fn for_each_entry<E>(
        &self,
        mut f: impl FnMut(&[u8], SequenceNumber, ValueType, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        for entry in self.core.map.iter() {
            let mk = entry.key();
            if let Ok(vtype) = ValueType::try_from(mk.value_type_raw()) {
                f(mk.user_key(), mk.sequence(), vtype, entry.value().as_ref())?;
            }
        }
        Ok(())
    }

    pub fn fragmented_range_tombstones(&self) -> Arc<FragmentedRangeTombstones> {
        Arc::clone(&self.fragmented_rts)
    }

    #[inline]
    pub fn has_range_tombstones(&self) -> bool {
        self.core.has_range_tombstones.load(Ordering::Acquire)
    }

    pub fn raw_range_tombstones(&self) -> Vec<RangeTombstone> {
        self.core.range_tombstones.read().clone()
    }

    pub fn stats(&self) -> MemTableStats {
        self.core.stats()
    }

    pub fn approximate_memory_usage(&self) -> usize {
        self.core.approx_bytes.load(Ordering::Relaxed)
    }

    /// 返回冻结视图共享的 `MemTable` Bloom 堆内存字节数.
    pub fn bloom_memory_bytes(&self) -> usize {
        self.core
            .bloom
            .get()
            .map_or(0, |bloom| bloom.memory_bytes())
    }

    pub fn is_empty(&self) -> bool {
        self.core.entry_count.load(Ordering::Relaxed) == 0 && self.fragmented_rts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn multiversion_snapshot_visibility_and_merge_states() {
        let mem = MemTable::new(1, 1);
        mem.put(b"k1", b"v10", 10).unwrap();
        mem.put(b"k1", b"v20", 20).unwrap();
        mem.delete(b"k1", 30).unwrap();

        assert_eq!(mem.get(b"k1", 5), MemLookup::NotFound);
        assert_eq!(
            mem.get(b"k1", 10),
            MemLookup::Found(Bytes::from_static(b"v10"))
        );
        assert_eq!(
            mem.get(b"k1", 25),
            MemLookup::Found(Bytes::from_static(b"v20"))
        );
        assert_eq!(mem.get(b"k1", 30), MemLookup::Deleted);

        // Merge 链顺序验证 (旧到新)
        mem.merge(b"m_partial", b"op1", 11).unwrap();
        mem.merge(b"m_partial", b"op2", 12).unwrap();
        assert_eq!(
            mem.get(b"m_partial", 20),
            MemLookup::MergePartial {
                operands: vec![Bytes::from_static(b"op1"), Bytes::from_static(b"op2")]
            }
        );

        mem.put(b"m_base", b"base", 10).unwrap();
        mem.merge(b"m_base", b"op1", 11).unwrap();
        mem.merge(b"m_base", b"op2", 12).unwrap();
        assert_eq!(
            mem.get(b"m_base", 20),
            MemLookup::MergeWithBase {
                base: Bytes::from_static(b"base"),
                operands: vec![Bytes::from_static(b"op1"), Bytes::from_static(b"op2")]
            }
        );

        mem.delete(b"m_del", 10).unwrap();
        mem.merge(b"m_del", b"op1", 11).unwrap();
        assert_eq!(
            mem.get(b"m_del", 20),
            MemLookup::MergeWithDeletion {
                operands: vec![Bytes::from_static(b"op1")]
            }
        );
    }

    #[test]
    fn range_tombstone_and_freeze_behavior() {
        let mem = MemTable::new(2, 5);
        mem.put(b"b", b"old", 10).unwrap();
        mem.merge(b"c", b"old_op", 11).unwrap();
        mem.delete_range(b"a", b"d", 15).unwrap();
        mem.merge(b"c", b"new_op", 20).unwrap();

        assert_eq!(mem.get(b"b", 20), MemLookup::Deleted);
        assert_eq!(
            mem.get(b"c", 20),
            MemLookup::MergeWithDeletion {
                operands: vec![Bytes::from_static(b"new_op")]
            }
        );

        let imm = mem.freeze();
        assert!(mem.is_frozen());
        assert!(matches!(
            mem.put(b"x", b"y", 25),
            Err(Error::InvalidState(_))
        ));
        assert_eq!(imm.get(b"b", 20), MemLookup::Deleted);
        assert_eq!(
            imm.get(b"c", 20),
            MemLookup::MergeWithDeletion {
                operands: vec![Bytes::from_static(b"new_op")]
            }
        );
        assert!(!imm.fragmented_range_tombstones().is_empty());
        assert_eq!(imm.raw_range_tombstones().len(), 1);
    }

    #[test]
    fn memtable_bloom_read_path_delete_freeze_and_accounting() {
        let mem = MemTable::new_with_bloom(10, 1, 0.02, 256 * 1024);
        assert_eq!(mem.bloom_memory_bytes(), 0);
        assert_eq!(mem.get(b"alpha", 1), MemLookup::NotFound);

        let delta = mem.put(b"alpha", b"v1", 1).unwrap();
        let bloom_bytes = mem.bloom_memory_bytes();
        assert!(bloom_bytes > 0);
        assert!(delta >= bloom_bytes + b"alpha".len() + 8 + 2 + SKIPLIST_NODE_OVERHEAD);
        assert!(mem.stats().approximate_memory_bytes >= bloom_bytes);
        assert_eq!(
            mem.get(b"alpha", 1),
            MemLookup::Found(Bytes::from_static(b"v1"))
        );
        assert_eq!(mem.get(b"missing", 1), MemLookup::NotFound);

        mem.delete(b"only_del", 2).unwrap();
        assert_eq!(mem.get(b"only_del", 2), MemLookup::Deleted);
        assert_eq!(mem.get(b"only_del", 1), MemLookup::NotFound);

        mem.merge(b"m_only", b"op", 3).unwrap();
        assert_eq!(
            mem.get(b"m_only", 3),
            MemLookup::MergePartial {
                operands: vec![Bytes::from_static(b"op")]
            }
        );

        mem.delete_range(b"r_a", b"r_z", 4).unwrap();
        assert_eq!(mem.get(b"r_m", 4), MemLookup::Deleted);
        assert_eq!(mem.get(b"r_m", 3), MemLookup::NotFound);

        let imm = mem.freeze();
        assert_eq!(imm.bloom_memory_bytes(), bloom_bytes);
        assert_eq!(
            imm.get(b"alpha", 1),
            MemLookup::Found(Bytes::from_static(b"v1"))
        );
        assert_eq!(imm.get(b"r_m", 4), MemLookup::Deleted);
        assert_eq!(imm.get(b"absent", 4), MemLookup::NotFound);
        assert_eq!(
            imm.approximate_memory_usage(),
            mem.approximate_memory_usage()
        );
    }

    #[test]
    fn memtable_bloom_disabled_and_concurrent_writers_no_false_negative() {
        let plain = MemTable::new(11, 1);
        plain.put(b"k", b"v", 1).unwrap();
        assert_eq!(plain.bloom_memory_bytes(), 0);
        assert_eq!(
            plain.stats().approximate_memory_bytes,
            1 + 8 + 1 + SKIPLIST_NODE_OVERHEAD
        );

        let mem = Arc::new(MemTable::new_with_bloom(12, 1, 0.05, 1024 * 1024));
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let m = Arc::clone(&mem);
                thread::spawn(move || {
                    for i in 0..100u64 {
                        let seq = t * 100 + i + 1;
                        let key = format!("bloom_k_{t}_{i}");
                        m.put(key.as_bytes(), b"val", seq).unwrap();
                        assert!(matches!(m.get(key.as_bytes(), seq), MemLookup::Found(_)));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let bloom_bytes = mem.bloom_memory_bytes();
        assert!(bloom_bytes >= 50 * 1024);
        assert!(mem.stats().approximate_memory_bytes >= bloom_bytes);
        for t in 0..8u64 {
            for i in 0..100u64 {
                let key = format!("bloom_k_{t}_{i}");
                assert!(matches!(mem.get(key.as_bytes(), 800), MemLookup::Found(_)));
            }
        }
    }

    #[test]
    fn concurrent_writers_and_readers_stats_consistent() {
        let mem = Arc::new(MemTable::new(3, 1));
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let m = Arc::clone(&mem);
                thread::spawn(move || {
                    for i in 0..100u64 {
                        let seq = t * 100 + i + 1;
                        let key = format!("k_{t}_{i}");
                        m.put(key.as_bytes(), b"val", seq).unwrap();
                        assert!(matches!(m.get(key.as_bytes(), seq), MemLookup::Found(_)));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let st = mem.stats();
        assert_eq!(st.entry_count, 800);
        assert_eq!(st.min_seq, 1);
        assert_eq!(st.max_seq, 800);
        assert!(st.approximate_memory_bytes > 0);
    }
}
