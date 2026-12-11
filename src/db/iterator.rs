//! 统一双向 `DBIterator` (聚合 `MemTable` / `ImmutableMemTable` / `SSTable` 与 `DeleteRange` 掩盖).

use std::sync::Arc;

use bytes::Bytes;

use crate::common::{
    Error, FragmentedRangeTombstones, InternalIterator, MAX_SEQUENCE, MergeOutput, RangeTombstone,
    ReadOptions, Result, SequenceNumber, ValueType, check_sequence, encode_internal_key_buffered,
    extract_sequence, extract_user_key, extract_value_type,
};
use crate::compaction::{LevelConcatIterator, MergingIterator};
use crate::db::inner::DbInner;
use crate::db::super_version::{ColumnFamilyData, SstReadEnv, SuperVersion};

/// 跨多层并发安全只读快照双向迭代器 (`'static`).
pub struct DBIterator {
    db: Arc<DbInner>,
    sv: Option<Arc<SuperVersion>>,
    read_seq: SequenceNumber,
    read_opts: ReadOptions,
    merge_iter: MergingIterator,
    range_tombstones: FragmentedRangeTombstones,
    current_key: Vec<u8>,
    current_value: Vec<u8>,
    scratch_key: Vec<u8>,
    value_in_merge_iter: bool,
    valid: bool,
    err: Option<Error>,
}

fn sst_overlaps_bounds(
    meta: &crate::manifest::FileMetaData,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
) -> bool {
    if lo.is_some_and(|l| meta.largest_user_key() < l) {
        return false;
    }
    if hi.is_some_and(|h| meta.smallest_user_key() >= h) {
        return false;
    }
    true
}

/// 仅当 `[lo, hi)` 严格落在同一提取前缀区间 `[prefix, prefix_next)` 内时返回 `Some(prefix)`.
fn single_scan_prefix<'a>(
    sv: &SuperVersion,
    lo: Option<&'a [u8]>,
    hi: Option<&[u8]>,
) -> Option<&'a [u8]> {
    let extractor = sv.cf_options.prefix_extractor.as_ref()?;
    let l = lo?;
    let h = hi?;
    if !extractor.in_domain(l) {
        return None;
    }
    let prefix = extractor.transform(l);
    if prefix.is_empty() {
        return None;
    }
    if let Some(pos) = prefix.iter().rposition(|&b| b < 0xff) {
        let len = pos + 1;
        if h.len() > len {
            return None;
        }
        let mut upper = [0u8; 256];
        if len <= upper.len() {
            upper[..len].copy_from_slice(&prefix[..len]);
            upper[pos] += 1;
            if h > &upper[..len] {
                return None;
            }
        } else {
            let mut v = prefix[..len].to_vec();
            v[pos] += 1;
            if h > v.as_slice() {
                return None;
            }
        }
    }
    Some(prefix)
}

#[allow(clippy::too_many_arguments)]
fn open_level_sst_iter(
    sv: &SuperVersion,
    lvl: usize,
    idx: usize,
    meta: &crate::manifest::FileMetaData,
    env: &SstReadEnv<'_>,
    opener: &crate::sstable::SstTableOpener,
    read_opts: &ReadOptions,
    scan_prefix: Option<&[u8]>,
    children: &mut Vec<Box<dyn InternalIterator>>,
    all_rts: &mut Vec<RangeTombstone>,
) -> Result<()> {
    if let Some(reader) = sv
        .level_readers
        .get(lvl)
        .and_then(|l| l.get(idx))
        .and_then(|slot| slot.get())
    {
        if meta.has_range_tombstones {
            reader.range_tombstones().append_raw_to(all_rts);
        }
        if let Some(prefix) = scan_prefix
            && !reader.prefix_may_match(prefix)
        {
            return Ok(());
        }
        children.push(Box::new(reader.iter(read_opts.clone())));
        return Ok(());
    }
    let reader = if let Some(slot) = sv.level_readers.get(lvl).and_then(|l| l.get(idx))
        && sv.version.num_files() <= env.reader_cache.capacity()
    {
        let opened = opener.open(meta.file_number, meta.global_seqno)?;
        let _ = slot.set(Arc::clone(&opened));
        opened
    } else {
        opener.open(meta.file_number, meta.global_seqno)?
    };
    if meta.has_range_tombstones {
        reader.range_tombstones().append_raw_to(all_rts);
    }
    if let Some(prefix) = scan_prefix
        && !reader.prefix_may_match(prefix)
    {
        return Ok(());
    }
    children.push(Box::new(reader.iter(read_opts.clone())));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_l0_iterators(
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    opener: &crate::sstable::SstTableOpener,
    read_opts: &ReadOptions,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
    scan_prefix: Option<&[u8]>,
    children: &mut Vec<Box<dyn InternalIterator>>,
    all_rts: &mut Vec<RangeTombstone>,
) -> Result<()> {
    for (idx, meta) in sv.version.level(0).iter().enumerate() {
        if !sst_overlaps_bounds(meta, lo, hi) {
            continue;
        }
        open_level_sst_iter(
            sv,
            0,
            idx,
            meta,
            env,
            opener,
            read_opts,
            scan_prefix,
            children,
            all_rts,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_level_iterators(
    sv: &SuperVersion,
    lvl: usize,
    env: &SstReadEnv<'_>,
    opener: &crate::sstable::SstTableOpener,
    read_opts: &ReadOptions,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
    scan_prefix: Option<&[u8]>,
    children: &mut Vec<Box<dyn InternalIterator>>,
    all_rts: &mut Vec<RangeTombstone>,
) -> Result<()> {
    let level_files = sv.version.level(lvl);
    if level_files.is_empty() {
        return Ok(());
    }
    let start = lo.map_or(0, |l| {
        level_files.partition_point(|f| f.largest_user_key() < l)
    });
    let end = hi.map_or(level_files.len(), |h| {
        level_files.partition_point(|f| f.smallest_user_key() < h)
    });
    if start >= end {
        return Ok(());
    }
    let slice = &level_files[start..end];
    if slice.len() == 1 {
        return open_level_sst_iter(
            sv,
            lvl,
            start,
            &slice[0],
            env,
            opener,
            read_opts,
            scan_prefix,
            children,
            all_rts,
        );
    }
    for meta in slice {
        if meta.has_range_tombstones {
            let reader = opener.open(meta.file_number, meta.global_seqno)?;
            reader.range_tombstones().append_raw_to(all_rts);
        }
    }
    children.push(Box::new(LevelConcatIterator::new(
        slice.to_vec(),
        opener.clone(),
        read_opts.clone(),
    )));
    Ok(())
}

impl DBIterator {
    pub(crate) fn open(
        db: Arc<DbInner>,
        cf: &ColumnFamilyData,
        sv: Arc<SuperVersion>,
        env: &SstReadEnv<'_>,
        read_opts: ReadOptions,
        read_seq: SequenceNumber,
    ) -> Result<Self> {
        let mut children: Vec<Box<dyn InternalIterator>> = Vec::new();
        let mut all_rts: Vec<RangeTombstone> = Vec::new();
        let lo = read_opts.iterate_lower_bound.as_deref();
        let hi = read_opts.iterate_upper_bound.as_deref();
        let scan_prefix = single_scan_prefix(&sv, lo, hi);

        if !sv.active_mem.is_empty() {
            if sv.active_mem.has_range_tombstones() {
                all_rts.extend(sv.active_mem.raw_range_tombstones());
            }
            children.push(Box::new(sv.active_mem.iter()));
        }
        for imm in &sv.imm_mems {
            if imm.has_range_tombstones() {
                all_rts.extend(imm.raw_range_tombstones());
            }
            children.push(Box::new(imm.iter()));
        }

        let opener = cf.opener(env);
        add_l0_iterators(
            &sv,
            env,
            opener,
            &read_opts,
            lo,
            hi,
            scan_prefix,
            &mut children,
            &mut all_rts,
        )?;
        for lvl in 1..sv.version.max_levels() {
            add_level_iterators(
                &sv,
                lvl,
                env,
                opener,
                &read_opts,
                lo,
                hi,
                scan_prefix,
                &mut children,
                &mut all_rts,
            )?;
        }

        let range_tombstones = if all_rts.is_empty() {
            FragmentedRangeTombstones::default()
        } else {
            FragmentedRangeTombstones::from_tombstones(all_rts)
        };
        Ok(Self {
            db,
            sv: Some(sv),
            read_seq,
            read_opts,
            merge_iter: MergingIterator::new(children),
            range_tombstones,
            current_key: Vec::with_capacity(32),
            current_value: Vec::new(),
            scratch_key: Vec::with_capacity(32),
            value_in_merge_iter: false,
            valid: false,
            err: None,
        })
    }

    pub fn valid(&self) -> bool {
        self.err.is_none() && self.valid
    }

    pub fn key(&self) -> &[u8] {
        if self.valid() { &self.current_key } else { &[] }
    }

    pub fn value(&self) -> &[u8] {
        if !self.valid() {
            &[]
        } else if self.value_in_merge_iter {
            self.merge_iter.value()
        } else {
            &self.current_value
        }
    }

    pub fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(e.clone_error());
        }
        self.merge_iter.status()
    }

    pub fn seek_to_first(&mut self) {
        self.err = None;
        if let Some(lo) = self.read_opts.iterate_lower_bound.clone() {
            encode_internal_key_buffered(&lo, self.read_seq, ValueType::Put, |t| {
                self.merge_iter.seek(t);
            });
        } else {
            self.merge_iter.seek_to_first();
        }
        self.advance_forward();
    }

    pub fn seek_to_last(&mut self) {
        self.err = None;
        if let Some(hi) = self.read_opts.iterate_upper_bound.clone() {
            encode_internal_key_buffered(&hi, MAX_SEQUENCE, ValueType::Put, |t| {
                self.merge_iter.seek(t);
            });
            if self.merge_iter.valid() {
                self.merge_iter.prev();
            } else if self.merge_iter.status().is_ok() {
                self.merge_iter.seek_to_last();
            }
        } else {
            self.merge_iter.seek_to_last();
        }
        self.advance_backward();
    }

    pub fn seek(&mut self, target_user_key: &[u8]) {
        self.err = None;
        let effective = match &self.read_opts.iterate_lower_bound {
            Some(lo) if lo.as_ref() > target_user_key => lo.as_ref(),
            _ => target_user_key,
        };
        encode_internal_key_buffered(effective, self.read_seq, ValueType::Put, |t| {
            self.merge_iter.seek(t);
        });
        self.advance_forward();
    }

    pub fn seek_for_prev(&mut self, target_user_key: &[u8]) {
        self.err = None;
        if let Some(hi) = &self.read_opts.iterate_upper_bound
            && target_user_key >= hi.as_ref()
        {
            self.seek_to_last();
            return;
        }
        // 定位到目标 user_key 的最旧条目之前 (seq = 0, Merge) 再向前找或直接 seek_for_prev
        encode_internal_key_buffered(target_user_key, 0, ValueType::RangeDelete, |t| {
            self.merge_iter.seek_for_prev(t);
        });
        self.advance_backward();
    }

    pub fn next(&mut self) {
        if !self.valid() {
            return;
        }
        self.skip_current_key_forward();
        self.advance_forward();
    }

    pub fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        self.skip_current_key_backward();
        self.advance_backward();
    }

    fn skip_current_key_forward(&mut self) {
        while self.merge_iter.valid()
            && extract_user_key(self.merge_iter.key()) == self.current_key.as_slice()
        {
            self.merge_iter.next();
        }
    }

    fn skip_current_key_backward(&mut self) {
        while self.merge_iter.valid()
            && extract_user_key(self.merge_iter.key()) == self.current_key.as_slice()
        {
            self.merge_iter.prev();
        }
    }

    fn skip_scratch_key_forward(&mut self) {
        while self.merge_iter.valid()
            && extract_user_key(self.merge_iter.key()) == self.scratch_key.as_slice()
        {
            self.merge_iter.next();
        }
    }

    fn skip_scratch_key_backward(&mut self) {
        while self.merge_iter.valid()
            && extract_user_key(self.merge_iter.key()) == self.scratch_key.as_slice()
        {
            self.merge_iter.prev();
        }
    }

    fn in_bounds(&self, user_key: &[u8]) -> bool {
        let lo_ok = self
            .read_opts
            .iterate_lower_bound
            .as_deref()
            .is_none_or(|lo| user_key >= lo);
        let hi_ok = self
            .read_opts
            .iterate_upper_bound
            .as_deref()
            .is_none_or(|hi| user_key < hi);
        lo_ok && hi_ok
    }

    fn advance_forward(&mut self) {
        self.valid = false;
        self.value_in_merge_iter = false;
        while self.merge_iter.valid() {
            self.scratch_key.clear();
            self.scratch_key
                .extend_from_slice(extract_user_key(self.merge_iter.key()));
            if let Some(hi) = &self.read_opts.iterate_upper_bound
                && self.scratch_key.as_slice() >= hi.as_ref()
            {
                return;
            }
            if !self.in_bounds(&self.scratch_key) {
                self.skip_scratch_key_forward();
                continue;
            }
            match self.resolve_scratch_key_forward(true) {
                Ok(true) => {
                    std::mem::swap(&mut self.current_key, &mut self.scratch_key);
                    self.valid = true;
                    return;
                }
                Ok(false) => {
                    self.skip_scratch_key_forward();
                }
                Err(e) => {
                    self.err = Some(e);
                    return;
                }
            }
        }
        if let Err(e) = self.merge_iter.status() {
            self.err = Some(e);
        }
    }

    fn resolve_scratch_key_forward(&mut self, borrow_value: bool) -> Result<bool> {
        let rdel_seq = self
            .range_tombstones
            .max_covering_seq(&self.scratch_key, self.read_seq);
        let mut merge_ops: Vec<Bytes> = Vec::new();
        let mut base: Option<Vec<u8>> = None;
        let mut terminated = false;

        while self.merge_iter.valid()
            && extract_user_key(self.merge_iter.key()) == self.scratch_key.as_slice()
        {
            let ik = self.merge_iter.key();
            let vtype = extract_value_type(ik)?;
            let seq = extract_sequence(ik)?;
            check_sequence(seq)?;
            if seq > self.read_seq {
                self.merge_iter.next();
                continue;
            }
            if rdel_seq.is_some_and(|r| seq < r) {
                terminated = true;
                break;
            }
            match vtype {
                ValueType::Put => {
                    if merge_ops.is_empty() {
                        if borrow_value {
                            self.value_in_merge_iter = true;
                        } else {
                            self.value_in_merge_iter = false;
                            self.current_value.clear();
                            self.current_value
                                .extend_from_slice(self.merge_iter.value());
                        }
                        return Ok(true);
                    }
                    base = Some(self.merge_iter.value().to_vec());
                    terminated = true;
                    break;
                }
                ValueType::Delete | ValueType::RangeDelete => {
                    terminated = true;
                    break;
                }
                ValueType::Merge => {
                    merge_ops.push(Bytes::copy_from_slice(self.merge_iter.value()));
                    self.merge_iter.next();
                }
            }
        }
        self.merge_iter.status()?;
        self.value_in_merge_iter = false;

        if merge_ops.is_empty() {
            return if terminated {
                self.current_value.clear();
                if let Some(b) = base {
                    self.current_value.extend_from_slice(&b);
                    Ok(true)
                } else {
                    Ok(false)
                }
            } else {
                Ok(false)
            };
        }
        let Some(op) = self
            .sv
            .as_ref()
            .and_then(|sv| sv.cf_options.merge_operator.as_deref())
        else {
            return if let Some(b) = base {
                self.current_value.clear();
                self.current_value.extend_from_slice(&b);
                Ok(true)
            } else {
                Ok(false)
            };
        };
        merge_ops.reverse();
        let refs: Vec<&[u8]> = merge_ops.iter().map(Bytes::as_ref).collect();
        match op.full_merge(&self.scratch_key, base.as_deref(), &refs)? {
            MergeOutput::Put(v) => {
                self.current_value = v;
                Ok(true)
            }
            MergeOutput::Delete => Ok(false),
        }
    }

    fn advance_backward(&mut self) {
        self.valid = false;
        self.value_in_merge_iter = false;
        while self.merge_iter.valid() {
            self.scratch_key.clear();
            self.scratch_key
                .extend_from_slice(extract_user_key(self.merge_iter.key()));
            if let Some(lo) = &self.read_opts.iterate_lower_bound
                && self.scratch_key.as_slice() < lo.as_ref()
            {
                return;
            }
            if !self.in_bounds(&self.scratch_key) {
                self.skip_scratch_key_backward();
                continue;
            }
            // 反向移动到该 user_key 的最旧条目上之后, 切到正向位置收集该键全量可见版本
            self.skip_scratch_key_backward();
            let mut next_saved = false;
            if self.merge_iter.valid() {
                next_saved = true;
            } else if let Err(e) = self.merge_iter.status() {
                self.err = Some(e);
                return;
            }

            encode_internal_key_buffered(&self.scratch_key, self.read_seq, ValueType::Put, |t| {
                self.merge_iter.seek(t);
            });
            match self.resolve_scratch_key_forward(false) {
                Ok(true) => {
                    // 定位回该 user_key 的头部, 确保后续 prev() 能准确跳过整个 user_key
                    encode_internal_key_buffered(
                        &self.scratch_key,
                        MAX_SEQUENCE,
                        ValueType::Put,
                        |t| {
                            self.merge_iter.seek(t);
                        },
                    );
                    std::mem::swap(&mut self.current_key, &mut self.scratch_key);
                    self.valid = true;
                    return;
                }
                Ok(false) => {
                    if !next_saved {
                        return;
                    }
                    encode_internal_key_buffered(
                        &self.scratch_key,
                        MAX_SEQUENCE,
                        ValueType::Put,
                        |t| {
                            self.merge_iter.seek(t);
                        },
                    );
                    if self.merge_iter.valid() {
                        self.merge_iter.prev();
                    }
                }
                Err(e) => {
                    self.err = Some(e);
                    return;
                }
            }
        }
        if let Err(e) = self.merge_iter.status() {
            self.err = Some(e);
        }
    }
}

impl Drop for DBIterator {
    fn drop(&mut self) {
        self.merge_iter = MergingIterator::new(Vec::new());
        let _ = self.sv.take();
        if !self.db.is_shutting_down() {
            self.db.try_gc();
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::DB;
    use crate::common::{ColumnFamilyOptions, DbOptions, MergeOperator, WriteOptions};
    use crate::db::ColumnFamilyDescriptor;
    use crate::manifest::DEFAULT_CF_NAME;

    use super::*;

    struct ConcatMerge;

    impl MergeOperator for ConcatMerge {
        fn name(&self) -> &'static str {
            "concat"
        }

        fn full_merge(
            &self,
            _key: &[u8],
            existing_value: Option<&[u8]>,
            operands: &[&[u8]],
        ) -> Result<MergeOutput> {
            let mut out = existing_value.map_or_else(Vec::new, |v| v.to_vec());
            for op in operands {
                out.extend_from_slice(op);
            }
            Ok(MergeOutput::Put(out))
        }
    }

    #[test]
    fn db_iterator_zero_copy_value_borrow_forward_backward_merge_and_rdel() {
        let dir = TempDir::new().expect("tempdir");
        let mut cf_opts = ColumnFamilyOptions::for_testing();
        cf_opts.merge_operator = Some(Arc::new(ConcatMerge));
        let db = DB::open_cf(
            dir.path(),
            DbOptions::for_testing(),
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        )
        .expect("open");
        let wo = WriteOptions::default();

        db.put(&wo, b"k1", b"v1_old").expect("p1");
        db.put(&wo, b"k1", b"v1_new").expect("p1b");
        db.put(&wo, b"k2", b"v2").expect("p2");
        db.delete(&wo, b"k2").expect("d2");
        db.put(&wo, b"k3", b"b3").expect("p3");
        db.merge(&wo, b"k3", b"+m1").expect("m3a");
        db.merge(&wo, b"k3", b"+m2").expect("m3b");
        db.put(&wo, b"k4", b"v4").expect("p4");
        db.put(&wo, b"k5", b"v5").expect("p5");
        db.delete_range(&wo, b"k4", b"k5").expect("dr");
        db.flush().expect("flush");
        db.put(&wo, b"k6", b"v6").expect("p6");

        let it_snap = db.iter(ReadOptions::default()).expect("iter");
        // 快照后写入的新值不可见
        db.put(&wo, b"k6", b"v6_future").expect("p6_fut");

        let mut it = it_snap;
        let mut forward = Vec::new();
        it.seek_to_first();
        while it.valid() {
            forward.push((it.key().to_vec(), it.value().to_vec()));
            it.next();
        }
        assert_eq!(
            forward,
            vec![
                (b"k1".to_vec(), b"v1_new".to_vec()),
                (b"k3".to_vec(), b"b3+m1+m2".to_vec()),
                (b"k5".to_vec(), b"v5".to_vec()),
                (b"k6".to_vec(), b"v6".to_vec()),
            ]
        );

        let mut backward = Vec::new();
        it.seek_to_last();
        while it.valid() {
            backward.push((it.key().to_vec(), it.value().to_vec()));
            it.prev();
        }
        backward.reverse();
        assert_eq!(backward, forward);

        // 双向交替转向
        it.seek(b"k3");
        assert!(it.valid() && it.key() == b"k3" && it.value() == b"b3+m1+m2");
        it.next();
        assert!(it.valid() && it.key() == b"k5" && it.value() == b"v5");
        it.prev();
        assert!(it.valid() && it.key() == b"k3" && it.value() == b"b3+m1+m2");
        it.prev();
        assert!(it.valid() && it.key() == b"k1" && it.value() == b"v1_new");

        it.seek_for_prev(b"k4");
        assert!(it.valid() && it.key() == b"k3" && it.value() == b"b3+m1+m2");
    }
}
