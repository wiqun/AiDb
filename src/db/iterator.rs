//! 统一双向 `DBIterator` (聚合 `MemTable` / `ImmutableMemTable` / `SSTable` 与 `DeleteRange` 掩盖).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;

use crate::common::{
    Error, FragmentedRangeTombstones, InternalIterator, MAX_SEQUENCE, MergeOutput, RangeTombstone,
    ReadOptions, Result, SequenceNumber, ValueType, check_sequence, encode_internal_key_buffered,
    extract_sequence, extract_user_key, extract_value_type,
};
use crate::compaction::{LevelConcatIterator, MergingIterator};
use crate::db::inner::DbInner;
use crate::db::super_version::{SstReadEnv, SuperVersion};
use crate::sstable::{SSTableReader, sst_path};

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
    valid: bool,
    err: Option<Error>,
}

impl DBIterator {
    pub(crate) fn open(
        db: Arc<DbInner>,
        sv: Arc<SuperVersion>,
        env: &SstReadEnv<'_>,
        read_opts: ReadOptions,
        read_seq: SequenceNumber,
    ) -> Result<Self> {
        let mut children: Vec<Box<dyn InternalIterator>> = Vec::new();
        let mut all_rts: Vec<RangeTombstone> = Vec::new();

        if !sv.active_mem.is_empty() {
            all_rts.extend(sv.active_mem.raw_range_tombstones());
            children.push(Box::new(sv.active_mem.iter()));
        }

        for imm in &sv.imm_mems {
            all_rts.extend(imm.raw_range_tombstones());
            children.push(Box::new(imm.iter()));
        }

        for meta in sv.version.level(0) {
            let reader = env.reader_cache.get_or_open(meta.file_number, || {
                let path = sst_path(env.db_dir, meta.file_number);
                SSTableReader::open(
                    env.fs.as_ref(),
                    &path,
                    env.open_options(meta, &sv.cf_options),
                )
            })?;
            if meta.has_range_tombstones {
                for frag in reader.range_tombstones().fragments() {
                    for &seq in &frag.seqs {
                        let effective = if seq == 0 && meta.global_seqno != 0 {
                            meta.global_seqno
                        } else {
                            seq
                        };
                        all_rts.push(RangeTombstone {
                            start: frag.start.clone(),
                            end: frag.end.clone(),
                            sequence: effective,
                        });
                    }
                }
            }
            children.push(Box::new(reader.iter(read_opts.clone())));
        }

        for lvl in 1..sv.version.max_levels() {
            let files = sv.version.level(lvl).to_vec();
            if files.is_empty() {
                continue;
            }
            for meta in &files {
                if meta.has_range_tombstones {
                    let reader = env.reader_cache.get_or_open(meta.file_number, || {
                        let path = sst_path(env.db_dir, meta.file_number);
                        SSTableReader::open(
                            env.fs.as_ref(),
                            &path,
                            env.open_options(meta, &sv.cf_options),
                        )
                    })?;
                    for frag in reader.range_tombstones().fragments() {
                        for &seq in &frag.seqs {
                            let effective = if seq == 0 && meta.global_seqno != 0 {
                                meta.global_seqno
                            } else {
                                seq
                            };
                            all_rts.push(RangeTombstone {
                                start: frag.start.clone(),
                                end: frag.end.clone(),
                                sequence: effective,
                            });
                        }
                    }
                }
            }
            let base_opts = env.open_options(&files[0], &sv.cf_options);
            children.push(Box::new(
                LevelConcatIterator::new(
                    files,
                    env.db_dir.to_path_buf(),
                    Arc::clone(env.fs),
                    base_opts,
                    read_opts.clone(),
                )
                .with_reader_cache(Arc::clone(env.reader_cache)),
            ));
        }

        let range_tombstones = FragmentedRangeTombstones::from_tombstones(all_rts);
        Ok(Self {
            db,
            sv: Some(sv),
            read_seq,
            read_opts,
            merge_iter: MergingIterator::new(children),
            range_tombstones,
            current_key: Vec::with_capacity(64),
            current_value: Vec::with_capacity(256),
            scratch_key: Vec::with_capacity(64),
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
        if self.valid() {
            &self.current_value
        } else {
            &[]
        }
    }

    pub fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(crate::db::write_thread::clone_error(e));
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
        self.scratch_key.clear();
        self.scratch_key.extend_from_slice(&self.current_key);
        self.skip_scratch_key_forward();
        self.advance_forward();
    }

    pub fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        self.scratch_key.clear();
        self.scratch_key.extend_from_slice(&self.current_key);
        self.skip_scratch_key_backward();
        self.advance_backward();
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
            match self.resolve_scratch_key_forward() {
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

    fn resolve_scratch_key_forward(&mut self) -> Result<bool> {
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
                        self.current_value.clear();
                        self.current_value
                            .extend_from_slice(self.merge_iter.value());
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
            match self.resolve_scratch_key_forward() {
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
        if !self.db.is_shutting_down() && self.db.has_obsolete_ssts.load(Ordering::Acquire) {
            crate::db::background::gc_obsolete_files(&self.db);
        }
    }
}
