//! 一致性 `Snapshot` 与活跃快照序列号追踪 (`SnapshotList`).

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;

use crate::common::{DbOp, ReadOptions, Result, SequenceNumber};
use crate::db::inner::DbInner;
use crate::db::iterator::DBIterator;
use crate::db::options::{ColumnFamilyHandle, PinnableSlice};

/// 活跃快照序列号引用计数集合 (`active_sequences()` 返回严格升序).
#[derive(Default)]
pub struct SnapshotList {
    counts: Mutex<BTreeMap<SequenceNumber, usize>>,
}

impl SnapshotList {
    pub fn acquire(&self, seq: SequenceNumber) {
        let mut guard = self.counts.lock();
        *guard.entry(seq).or_insert(0) += 1;
    }

    pub fn release(&self, seq: SequenceNumber) {
        let mut guard = self.counts.lock();
        if let Some(cnt) = guard.get_mut(&seq) {
            if *cnt <= 1 {
                guard.remove(&seq);
            } else {
                *cnt -= 1;
            }
        }
    }

    /// 返回当前所有活跃快照的严格升序序列号列表.
    pub fn active_sequences(&self) -> Vec<SequenceNumber> {
        self.counts.lock().keys().copied().collect()
    }

    /// 返回当前活跃快照引用总数.
    pub fn active_count(&self) -> usize {
        self.counts.lock().values().sum()
    }
}

/// 跨 `ColumnFamily` 一致性只读时间点快照 (`Drop` 自动释放引用).
pub struct Snapshot {
    db: Arc<DbInner>,
    sequence: SequenceNumber,
}

impl Snapshot {
    pub(crate) fn new(db: Arc<DbInner>, sequence: SequenceNumber) -> Self {
        db.snapshots.acquire(sequence);
        Self { db, sequence }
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
        self.db.snapshots.release(self.sequence);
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
