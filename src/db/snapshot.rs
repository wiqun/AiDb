//! 一致性 `Snapshot` 与活跃快照序列号追踪 (`SnapshotList`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::common::{DbOp, ReadOptions, Result, SequenceNumber};
use crate::db::inner::DbInner;
use crate::db::iterator::DBIterator;
use crate::db::options::{ColumnFamilyHandle, PinnableSlice};

/// 无锁槽位表容量; 超出容量时回退到受互斥锁保护的溢出计数表.
const SNAPSHOT_SLOT_COUNT: usize = 256;
/// `Snapshot` 占用溢出表的槽位标记.
const OVERFLOW_SLOT: u32 = u32::MAX;

#[repr(align(64))]
struct SnapshotSlot {
    seq: AtomicU64,
}

impl SnapshotSlot {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
        }
    }
}

/// 活跃快照序列号追踪结构: 常规路径通过分片缓存行对齐原子槽位无锁 `acquire`/`release`, 溢出回退有界互斥表.
pub struct SnapshotList {
    slots: Box<[SnapshotSlot]>,
    next_hint: AtomicUsize,
    overflow: Mutex<BTreeMap<SequenceNumber, usize>>,
}

impl Default for SnapshotList {
    fn default() -> Self {
        let slots: Vec<SnapshotSlot> = (0..SNAPSHOT_SLOT_COUNT)
            .map(|_| SnapshotSlot::new())
            .collect();
        Self {
            slots: slots.into_boxed_slice(),
            next_hint: AtomicUsize::new(0),
            overflow: Mutex::new(BTreeMap::new()),
        }
    }
}

impl SnapshotList {
    /// 登记一个活跃快照序列号, 返回释放令牌 (无锁槽位索引或溢出标记).
    pub fn acquire(&self, seq: SequenceNumber) -> u32 {
        let encoded = seq.wrapping_add(1);
        if encoded != 0 {
            let start = self.next_hint.fetch_add(1, Ordering::Relaxed) & (SNAPSHOT_SLOT_COUNT - 1);
            for offset in 0..SNAPSHOT_SLOT_COUNT {
                let idx = (start + offset) & (SNAPSHOT_SLOT_COUNT - 1);
                if let Some(slot) = self.slots.get(idx)
                    && slot
                        .seq
                        .compare_exchange(0, encoded, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                {
                    return idx as u32;
                }
            }
        }
        let mut overflow = self.overflow.lock();
        *overflow.entry(seq).or_insert(0) += 1;
        OVERFLOW_SLOT
    }

    /// 释放快照令牌并立即清理对应槽位或溢出引用.
    pub fn release(&self, seq: SequenceNumber, token: u32) {
        if token == OVERFLOW_SLOT {
            let mut overflow = self.overflow.lock();
            if let Some(cnt) = overflow.get_mut(&seq) {
                if *cnt <= 1 {
                    overflow.remove(&seq);
                } else {
                    *cnt -= 1;
                }
            }
            return;
        }
        let encoded = seq.wrapping_add(1);
        if encoded != 0
            && let Some(slot) = self.slots.get(token as usize)
        {
            let _ = slot
                .seq
                .compare_exchange(encoded, 0, Ordering::Release, Ordering::Relaxed);
        }
    }

    /// 汇总当前全部活跃快照序列号并去重排序, 返回严格升序列表.
    pub fn active_sequences(&self) -> Vec<SequenceNumber> {
        let mut seqs = Vec::new();
        for slot in self.slots.iter() {
            let encoded = slot.seq.load(Ordering::Acquire);
            if encoded != 0 {
                seqs.push(encoded - 1);
            }
        }
        {
            let overflow = self.overflow.lock();
            seqs.extend(overflow.keys().copied());
        }
        seqs.sort_unstable();
        seqs.dedup();
        seqs
    }

    /// 返回当前活跃快照引用总数.
    pub fn active_count(&self) -> usize {
        let mut total = 0usize;
        for slot in self.slots.iter() {
            if slot.seq.load(Ordering::Acquire) != 0 {
                total += 1;
            }
        }
        let overflow = self.overflow.lock();
        for cnt in overflow.values() {
            total += *cnt;
        }
        total
    }
}

/// 跨 `ColumnFamily` 一致性只读时间点快照 (`Drop` 自动释放引用).
pub struct Snapshot {
    db: Arc<DbInner>,
    sequence: SequenceNumber,
    token: u32,
}

impl Snapshot {
    pub(crate) fn new(db: Arc<DbInner>, sequence: SequenceNumber) -> Self {
        let token = db.snapshots.acquire(sequence);
        Self {
            db,
            sequence,
            token,
        }
    }

    pub fn sequence(&self) -> SequenceNumber {
        self.sequence
    }

    pub fn get(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let cf = self.db.default_cf()?;
        self.get_cf(&cf, opts, key)
    }

    pub fn get_cf(
        &self,
        cf: &ColumnFamilyHandle,
        opts: &ReadOptions,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        Ok(self.get_pinned_cf(cf, opts, key)?.map(|p| p.to_vec()))
    }

    pub fn get_pinned(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<PinnableSlice>> {
        let cf = self.db.default_cf()?;
        self.get_pinned_cf(&cf, opts, key)
    }

    pub fn get_pinned_cf(
        &self,
        cf: &ColumnFamilyHandle,
        opts: &ReadOptions,
        key: &[u8],
    ) -> Result<Option<PinnableSlice>> {
        let start = self.db.statistics.begin_op_sample(DbOp::Get);
        let res = self
            .db
            .get_cf_at(cf.id(), opts, key, self.sequence)?
            .map(PinnableSlice);
        self.db.statistics.finish_op_sample(DbOp::Get, start);
        Ok(res)
    }

    pub fn iter(&self, opts: ReadOptions) -> Result<DBIterator> {
        let cf = self.db.default_cf()?;
        self.iter_cf(&cf, opts)
    }

    pub fn iter_cf(&self, cf: &ColumnFamilyHandle, opts: ReadOptions) -> Result<DBIterator> {
        let start = self.db.statistics.begin_op_sample(DbOp::Iter);
        let iter = self.db.iter_cf_at(cf.id(), opts, self.sequence)?;
        self.db.statistics.finish_op_sample(DbOp::Iter, start);
        Ok(iter)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.db.snapshots.release(self.sequence, self.token);
    }
}

impl Clone for Snapshot {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.db), self.sequence)
    }
}

impl From<Bytes> for PinnableSlice {
    fn from(value: Bytes) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::thread;

    use super::*;

    #[test]
    fn duplicate_sequence_refcounts_and_release_cleanup() {
        let list = SnapshotList::default();
        let mut tokens: Vec<_> = (0..8).map(|_| list.acquire(42)).collect();
        let zero = list.acquire(0);
        let seven = list.acquire(7);
        assert_eq!(list.active_count(), 10);
        assert_eq!(list.active_sequences(), vec![0, 7, 42]);

        for token in tokens.drain(..3) {
            list.release(42, token);
        }
        assert_eq!(list.active_count(), 7);
        assert_eq!(list.active_sequences(), vec![0, 7, 42]);

        for token in tokens {
            list.release(42, token);
        }
        list.release(0, zero);
        list.release(7, seven);
        assert_eq!(list.active_count(), 0);
        assert!(list.active_sequences().is_empty());
    }

    #[test]
    fn overflow_slots_deduplicate_and_release_without_leak() {
        let list = SnapshotList::default();
        let mut tokens: Vec<_> = (0..(SNAPSHOT_SLOT_COUNT as u64 + 64))
            .map(|seq| (seq, list.acquire(seq)))
            .collect();
        let overflow_count = tokens
            .iter()
            .filter(|(_, token)| *token == OVERFLOW_SLOT)
            .count();
        assert!(overflow_count >= 64);
        let dup = list.acquire(5);
        assert_eq!(list.active_count(), tokens.len() + 1);
        let seqs = list.active_sequences();
        assert_eq!(seqs.len(), tokens.len());
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));

        list.release(5, dup);
        assert_eq!(list.active_count(), tokens.len());
        for (seq, token) in tokens.drain(..) {
            list.release(seq, token);
        }
        assert_eq!(list.active_count(), 0);
        assert!(list.active_sequences().is_empty());
    }

    #[test]
    fn concurrent_acquire_release_and_gather_linearizable_no_leak() {
        let list = Arc::new(SnapshotList::default());
        let anchor_seq = 777u64;
        let anchor = list.acquire(anchor_seq);
        let stop = Arc::new(AtomicBool::new(false));

        let mut handles = Vec::new();
        for t in 0..4u64 {
            let list = Arc::clone(&list);
            handles.push(thread::spawn(move || {
                for i in 0..1500u64 {
                    let seq = if i % 3 == 0 { 7 } else { t * 1000 + i };
                    let token = list.acquire(seq);
                    let active = list.active_sequences();
                    assert!(
                        active.binary_search(&seq).is_ok(),
                        "held snapshot seq {seq} must be gathered"
                    );
                    assert!(active.windows(2).all(|w| w[0] < w[1]));
                    list.release(seq, token);
                }
            }));
        }
        for _ in 0..2 {
            let list = Arc::clone(&list);
            let stop = Arc::clone(&stop);
            handles.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let active = list.active_sequences();
                    assert!(active.binary_search(&anchor_seq).is_ok());
                    assert!(active.windows(2).all(|w| w[0] < w[1]));
                    assert!(list.active_count() >= 1);
                }
            }));
        }

        for _ in 0..4 {
            // 前 4 个是写线程; 等待它们完成后停止扫描线程.
            let h = handles.remove(0);
            h.join().expect("worker join");
        }
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().expect("scanner join");
        }
        list.release(anchor_seq, anchor);
        assert_eq!(list.active_count(), 0);
        assert!(list.active_sequences().is_empty());
    }
}
