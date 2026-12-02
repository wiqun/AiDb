//! `CompactionJob` 多路归并落盘执行器与故障孤儿清理.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use bytes::Bytes;

use crate::common::{
    ColumnFamilyOptions, CompactionPointReader, FileSystem, FragmentedRangeTombstones,
    InternalIterator, MAX_SEQUENCE, RangeTombstone, ReadOptions, Result, SequenceNumber,
    Statistics, ValueType, decode_internal_key, extract_user_key,
};
use crate::manifest::{FileMetaData, Version, VersionEdit};
use crate::sstable::{
    BlockedBloom2FilterPolicy, FilterPolicy, SSTableBuilderOptions, SSTableOpenOptions,
    SSTableReader, sst_path,
};

use crate::compaction::merging_iter::{LevelConcatIterator, MergingIterator, seek_user_key_start};
use crate::compaction::output_writer::{OutputWriterState, clip_kept_tombstones};
use crate::compaction::picker::{CompactionReason, CompactionTask, SubcompactionRange};
use crate::compaction::processor::KeyMergeProcessor;

/// `CompactionJob` 执行所需外部上下文与回调句柄.
pub struct CompactionExecutionContext {
    pub db_dir: PathBuf,
    pub fs: Arc<dyn FileSystem>,
    pub cf_options: ColumnFamilyOptions,
    pub base_open_options: SSTableOpenOptions,
    pub snapshot_seqs: Vec<SequenceNumber>,
    pub next_file_number: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub point_reader: Option<Arc<dyn CompactionPointReader>>,
    pub statistics: Option<Arc<Statistics>>,
    pub now_secs: u64,
}

/// `CompactionJob` 执行产出的原子元数据编辑与后置移除通知清单.
#[derive(Debug, Clone)]
pub struct CompactionOutput {
    pub edit: VersionEdit,
    pub output_files: Vec<Arc<FileMetaData>>,
    pub removed_latest_puts: Vec<Bytes>,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub is_trivial_move: bool,
    pub reason: CompactionReason,
}

struct SubcompactionResult {
    output_files: Vec<Arc<FileMetaData>>,
    removed_latest_puts: Vec<Bytes>,
    bytes_written: u64,
}

/// 单次 Leveled Compaction 执行作业.
pub struct CompactionJob {
    task: CompactionTask,
    version: Arc<Version>,
    ctx: CompactionExecutionContext,
}

impl CompactionJob {
    pub fn new(
        task: CompactionTask,
        version: Arc<Version>,
        ctx: CompactionExecutionContext,
    ) -> Self {
        Self { task, version, ctx }
    }

    /// 执行压实任务: 处理 `TrivialMove` 或并行 `Subcompaction`, 失败时自动清理孤儿文件.
    pub fn run(self) -> Result<CompactionOutput> {
        let bytes_read: u64 = self
            .task
            .input_files
            .iter()
            .chain(self.task.output_level_files.iter())
            .map(|f| f.file_size)
            .sum();

        if self.task.is_trivial_move {
            return self.finish_trivial_move(bytes_read);
        }

        let all_tombstones = self.collect_all_range_tombstones()?;
        let ranges = if self.task.subcompactions.is_empty() {
            vec![SubcompactionRange {
                start: None,
                end: None,
            }]
        } else {
            self.task.subcompactions.clone()
        };

        let sub_results = self.execute_subcompactions(&ranges, &all_tombstones);
        let results = match sub_results {
            Ok(res) => res,
            Err((err, created_files)) => {
                for fnum in created_files {
                    let _ = self.ctx.fs.remove_file(&sst_path(&self.ctx.db_dir, fnum));
                }
                return Err(err);
            }
        };

        let mut output_files = Vec::new();
        let mut removed_latest_puts = Vec::new();
        let mut bytes_written = 0u64;
        for res in results {
            output_files.extend(res.output_files);
            removed_latest_puts.extend(res.removed_latest_puts);
            bytes_written += res.bytes_written;
        }

        let mut edit = VersionEdit::default();
        for f in &self.task.input_files {
            edit.deleted_files
                .push((self.task.cf_id, self.task.input_level, f.file_number));
        }
        for f in &self.task.output_level_files {
            edit.deleted_files
                .push((self.task.cf_id, self.task.output_level, f.file_number));
        }
        for f in &output_files {
            edit.added_files
                .push((self.task.cf_id, self.task.output_level, Arc::clone(f)));
        }

        self.record_statistics(bytes_read, bytes_written);
        Ok(CompactionOutput {
            edit,
            output_files,
            removed_latest_puts,
            bytes_read,
            bytes_written,
            is_trivial_move: false,
            reason: self.task.reason,
        })
    }

    fn finish_trivial_move(self, bytes_read: u64) -> Result<CompactionOutput> {
        let mut edit = VersionEdit::default();
        let mut output_files = Vec::with_capacity(self.task.input_files.len());
        for f in &self.task.input_files {
            edit.deleted_files
                .push((self.task.cf_id, self.task.input_level, f.file_number));
            edit.added_files
                .push((self.task.cf_id, self.task.output_level, Arc::clone(f)));
            output_files.push(Arc::clone(f));
        }
        if let Some(stats) = &self.ctx.statistics {
            stats.trivial_moves.fetch_add(1, AtomicOrdering::Relaxed);
        }
        Ok(CompactionOutput {
            edit,
            output_files,
            removed_latest_puts: Vec::new(),
            bytes_read,
            bytes_written: 0,
            is_trivial_move: true,
            reason: self.task.reason,
        })
    }

    fn collect_all_range_tombstones(&self) -> Result<Vec<RangeTombstone>> {
        let mut out = Vec::new();
        for meta in self
            .task
            .input_files
            .iter()
            .chain(self.task.output_level_files.iter())
        {
            if !meta.has_range_tombstones {
                continue;
            }
            let reader = self.open_sst(meta)?;
            let mut seq_base = reader.range_tombstones();
            let _ = &mut seq_base;
            for frag in reader.range_tombstones().fragments() {
                for &seq in &frag.seqs {
                    let effective_seq = if seq == 0 && meta.global_seqno != 0 {
                        meta.global_seqno
                    } else {
                        seq
                    };
                    out.push(RangeTombstone {
                        start: frag.start.clone(),
                        end: frag.end.clone(),
                        sequence: effective_seq,
                    });
                }
            }
        }
        Ok(out)
    }

    fn execute_subcompactions(
        &self,
        ranges: &[SubcompactionRange],
        all_tombstones: &[RangeTombstone],
    ) -> std::result::Result<Vec<SubcompactionResult>, (crate::common::Error, Vec<u64>)> {
        if ranges.len() == 1 {
            return match self.run_subcompaction(&ranges[0], all_tombstones) {
                Ok(res) => Ok(vec![res]),
                Err((e, created)) => Err((e, created)),
            };
        }

        std::thread::scope(|s| {
            let handles: Vec<_> = ranges
                .iter()
                .map(|r| s.spawn(move || self.run_subcompaction(r, all_tombstones)))
                .collect();

            let mut ok_results = Vec::with_capacity(handles.len());
            let mut first_err: Option<crate::common::Error> = None;
            let mut all_created = Vec::new();

            for h in handles {
                match h.join() {
                    Ok(Ok(res)) => {
                        for f in &res.output_files {
                            all_created.push(f.file_number);
                        }
                        ok_results.push(res);
                    }
                    Ok(Err((e, created))) => {
                        all_created.extend(created);
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Err(_) => {
                        if first_err.is_none() {
                            first_err = Some(crate::common::Error::BackgroundError(
                                "subcompaction worker panicked".into(),
                            ));
                        }
                    }
                }
            }

            if let Some(err) = first_err {
                Err((err, all_created))
            } else {
                Ok(ok_results)
            }
        })
    }

    fn run_subcompaction(
        &self,
        range: &SubcompactionRange,
        all_tombstones: &[RangeTombstone],
    ) -> std::result::Result<SubcompactionResult, (crate::common::Error, Vec<u64>)> {
        let mut created_files = Vec::new();
        match self.run_subcompaction_inner(range, all_tombstones, &mut created_files) {
            Ok(res) => Ok(res),
            Err(e) => Err((e, created_files)),
        }
    }

    fn run_subcompaction_inner(
        &self,
        range: &SubcompactionRange,
        all_tombstones: &[RangeTombstone],
        created_files: &mut Vec<u64>,
    ) -> Result<SubcompactionResult> {
        let is_bottommost = self.is_range_bottommost(range);
        let earliest_snap = self
            .ctx
            .snapshot_seqs
            .first()
            .copied()
            .unwrap_or(MAX_SEQUENCE);

        let rt_index = FragmentedRangeTombstones::from_tombstones(all_tombstones.iter().cloned());
        let processor = KeyMergeProcessor {
            output_level: self.task.output_level,
            is_bottommost,
            snapshots: &self.ctx.snapshot_seqs,
            range_tombstones: &rt_index,
            merge_operator: self.ctx.cf_options.merge_operator.as_ref(),
            compaction_filter: self.ctx.cf_options.compaction_filter.as_ref(),
            point_reader: self.ctx.point_reader.as_ref(),
        };

        let mut iter = self.build_merging_iterator()?;
        if let Some(start) = &range.start {
            seek_user_key_start(start, |t| iter.seek(t));
        } else {
            iter.seek_to_first();
        }

        let kept_tombstones =
            clip_kept_tombstones(all_tombstones, range, is_bottommost, earliest_snap);
        let mut writer_state = OutputWriterState::new(
            &self.ctx.db_dir,
            self.ctx.fs.as_ref(),
            self.builder_options(),
            self.ctx.cf_options.target_file_size_base,
            self.ctx.next_file_number.as_ref(),
            created_files,
            kept_tombstones,
        );
        let mut removed_latest_puts = Vec::new();

        while iter.valid() {
            let cur_user_key = extract_user_key(iter.key()).to_vec();
            if let Some(end) = &range.end
                && cur_user_key.as_slice() >= end.as_ref()
            {
                break;
            }

            let mut versions: Vec<(SequenceNumber, ValueType, Vec<u8>)> = Vec::new();
            while iter.valid() && extract_user_key(iter.key()) == cur_user_key.as_slice() {
                let (_, seq, vtype) = decode_internal_key(iter.key())?;
                versions.push((seq, vtype, iter.value().to_vec()));
                iter.next();
            }
            iter.status()?;

            let refs: Vec<(SequenceNumber, ValueType, &[u8])> = versions
                .iter()
                .map(|(s, t, v)| (*s, *t, v.as_slice()))
                .collect();
            let outcome = processor.process_user_key(&cur_user_key, &refs)?;
            if !outcome.entries.is_empty() {
                writer_state.maybe_rotate_for_next_user_key(&cur_user_key)?;
                for entry in outcome.entries {
                    writer_state.add_entry(&entry.internal_key, &entry.value)?;
                }
            }
            if outcome.removed_latest_put {
                removed_latest_puts.push(Bytes::from(cur_user_key));
            }
        }
        iter.status()?;

        writer_state.finish()?;

        Ok(SubcompactionResult {
            bytes_written: writer_state.bytes_written,
            output_files: writer_state.output_files,
            removed_latest_puts,
        })
    }

    fn build_merging_iterator(&self) -> Result<MergingIterator> {
        let ro = ReadOptions {
            fill_cache: false,
            verify_checksums: true,
            iterate_lower_bound: None,
            iterate_upper_bound: None,
        };
        let mut children: Vec<Box<dyn InternalIterator>> = Vec::new();
        if self.task.input_level == 0 {
            for meta in &self.task.input_files {
                let reader = self.open_sst(meta)?;
                children.push(Box::new(reader.iter(ro.clone())));
            }
        } else if !self.task.input_files.is_empty() {
            children.push(Box::new(LevelConcatIterator::new(
                self.task.input_files.clone(),
                self.ctx.db_dir.clone(),
                Arc::clone(&self.ctx.fs),
                self.ctx.base_open_options.clone(),
                ro.clone(),
            )));
        }

        if !self.task.output_level_files.is_empty() {
            children.push(Box::new(LevelConcatIterator::new(
                self.task.output_level_files.clone(),
                self.ctx.db_dir.clone(),
                Arc::clone(&self.ctx.fs),
                self.ctx.base_open_options.clone(),
                ro,
            )));
        }

        Ok(MergingIterator::new(children))
    }

    fn open_sst(&self, meta: &FileMetaData) -> Result<Arc<SSTableReader>> {
        let mut opts = self.ctx.base_open_options.clone();
        opts.file_number = meta.file_number;
        opts.global_seqno = (meta.global_seqno != 0).then_some(meta.global_seqno);
        let path = sst_path(&self.ctx.db_dir, meta.file_number);
        SSTableReader::open(self.ctx.fs.as_ref(), &path, opts)
    }

    fn is_range_bottommost(&self, range: &SubcompactionRange) -> bool {
        for lvl in (self.task.output_level + 1)..self.version.max_levels() {
            for f in self.version.level(lvl) {
                let left_ok = range
                    .start
                    .as_deref()
                    .is_none_or(|s| f.largest_user_key() >= s);
                let right_ok = range
                    .end
                    .as_deref()
                    .is_none_or(|e| f.smallest_user_key() < e);
                if left_ok && right_ok {
                    return false;
                }
            }
        }
        true
    }

    fn builder_options(&self) -> SSTableBuilderOptions {
        let cf = &self.ctx.cf_options;
        let compression = cf
            .compression_per_level
            .get(self.task.output_level)
            .copied()
            .unwrap_or(cf.compression);
        let filter_policy: Option<Arc<dyn FilterPolicy>> = if cf.bloom_false_positive_rate > 0.0 {
            Some(Arc::new(BlockedBloom2FilterPolicy::default()))
        } else {
            None
        };
        SSTableBuilderOptions {
            cf_id: self.task.cf_id,
            block_size: cf.block_size,
            block_restart_interval: cf.block_restart_interval,
            enable_block_hash_index: cf.enable_block_hash_index,
            compression,
            filter_policy,
            prefix_extractor: cf.prefix_extractor.clone(),
            creation_time: self.ctx.now_secs,
            oldest_key_time: self.ctx.now_secs,
        }
    }

    fn record_statistics(&self, bytes_read: u64, bytes_written: u64) {
        let Some(stats) = &self.ctx.statistics else {
            return;
        };
        stats
            .compaction_read_bytes
            .fetch_add(bytes_read, AtomicOrdering::Relaxed);
        stats
            .compaction_written_bytes
            .fetch_add(bytes_written, AtomicOrdering::Relaxed);
        match self.task.reason {
            CompactionReason::TombstoneDensity => {
                stats
                    .tombstone_compactions
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            CompactionReason::PeriodicCompaction => {
                stats
                    .periodic_compactions
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicU64;

    use tempfile::TempDir;

    use super::*;
    use crate::common::{
        CompactionFilter, FaultFs, FaultRule, FilterDecision, MergeOperator, MergeOutput, PosixFs,
        encode_internal_key,
    };
    use crate::compaction::output_writer::build_file_meta;
    use crate::compaction::picker::CompactionPicker;
    use crate::sstable::{SSTableBuilder, SstLookup};

    fn write_sst(
        fs: &dyn FileSystem,
        dir: &std::path::Path,
        fnum: u64,
        kvs: &[(&[u8], SequenceNumber, ValueType, &[u8])],
        rts: &[RangeTombstone],
    ) -> Arc<FileMetaData> {
        let path = sst_path(dir, fnum);
        let w = fs.create_writable(&path).expect("create");
        let mut b = SSTableBuilder::new(w, SSTableBuilderOptions::default()).expect("builder");
        for &(k, seq, vt, v) in kvs {
            b.add(&encode_internal_key(k, seq, vt), v).expect("add");
        }
        for rt in rts {
            b.add_range_tombstone(rt.clone()).expect("rt");
        }
        let out = b.finish().expect("finish");
        build_file_meta(fnum, out).expect("meta")
    }

    fn make_ctx(
        dir: &std::path::Path,
        fs: Arc<dyn FileSystem>,
        cf_options: ColumnFamilyOptions,
        next_num: Arc<AtomicU64>,
    ) -> CompactionExecutionContext {
        CompactionExecutionContext {
            db_dir: dir.to_path_buf(),
            fs,
            cf_options,
            base_open_options: SSTableOpenOptions::default(),
            snapshot_seqs: Vec::new(),
            next_file_number: Arc::new(move || next_num.fetch_add(1, AtomicOrdering::Relaxed)),
            point_reader: None,
            statistics: Some(Arc::new(Statistics::new())),
            now_secs: 1000,
        }
    }

    #[test]
    fn job_trivial_move_produces_metadata_only_edit() {
        let dir = TempDir::new().expect("tempdir");
        let fs = Arc::new(PosixFs);
        let m = write_sst(
            fs.as_ref(),
            dir.path(),
            1,
            &[(b"a", 10, ValueType::Put, b"v")],
            &[],
        );
        let v = Arc::new(Version::new(4).apply_edits(&[(0, m)], &[]).expect("apply"));
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;

        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        assert!(task.is_trivial_move);
        let ctx = make_ctx(dir.path(), fs, opts, Arc::new(AtomicU64::new(10)));
        let out = CompactionJob::new(task, v, ctx).run().expect("run");
        assert!(out.is_trivial_move);
        assert_eq!(out.bytes_written, 0);
        assert_eq!(out.edit.deleted_files, vec![(0, 0, 1)]);
        assert_eq!(out.edit.added_files.len(), 1);
        assert_eq!(out.edit.added_files[0].1, 1);
    }

    struct AddMerge;
    impl MergeOperator for AddMerge {
        fn name(&self) -> &str {
            "add"
        }
        fn full_merge(&self, _k: &[u8], base: Option<&[u8]>, ops: &[&[u8]]) -> Result<MergeOutput> {
            let mut sum: i64 = base
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            for op in ops {
                let d: i64 = std::str::from_utf8(op).unwrap_or("0").parse().unwrap_or(0);
                sum += d;
            }
            Ok(MergeOutput::Put(sum.to_string().into_bytes()))
        }
    }

    struct DropZeroFilter;
    impl CompactionFilter for DropZeroFilter {
        fn filter(&self, _l: usize, _k: &[u8], _v: &[u8]) -> FilterDecision {
            FilterDecision::Keep
        }
        fn filter_with_reader(
            &self,
            _l: usize,
            _k: &[u8],
            v: &[u8],
            _r: &dyn CompactionPointReader,
        ) -> FilterDecision {
            if v == b"0" {
                FilterDecision::Remove
            } else {
                FilterDecision::Keep
            }
        }
    }

    struct NoopPointReader;
    impl CompactionPointReader for NoopPointReader {
        fn get(&self, _k: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn job_end_to_end_merge_snapshot_filter_and_removal_list() {
        let dir = TempDir::new().expect("tempdir");
        let fs = Arc::new(PosixFs);
        let f_l0 = write_sst(
            fs.as_ref(),
            dir.path(),
            1,
            &[
                (b"k1", 30, ValueType::Merge, b"5"),
                (b"k2", 30, ValueType::Merge, b"-10"),
            ],
            &[],
        );
        let f_l1 = write_sst(
            fs.as_ref(),
            dir.path(),
            2,
            &[
                (b"k1", 10, ValueType::Put, b"10"),
                (b"k2", 10, ValueType::Put, b"10"),
            ],
            &[],
        );
        let v = Arc::new(
            Version::new(4)
                .apply_edits(&[(0, f_l0), (1, f_l1)], &[])
                .expect("apply"),
        );

        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;
        opts.merge_operator = Some(Arc::new(AddMerge));
        opts.compaction_filter = Some(Arc::new(DropZeroFilter));

        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        let mut ctx = make_ctx(dir.path(), fs.clone(), opts, Arc::new(AtomicU64::new(100)));
        ctx.point_reader = Some(Arc::new(NoopPointReader));
        let out = CompactionJob::new(task, v, ctx).run().expect("run");

        assert_eq!(out.removed_latest_puts, vec![Bytes::from_static(b"k2")]);
        assert_eq!(out.output_files.len(), 1);
        let r = SSTableReader::open(
            fs.as_ref(),
            &sst_path(dir.path(), out.output_files[0].file_number),
            SSTableOpenOptions::default(),
        )
        .expect("open");
        assert_eq!(
            r.get(&ReadOptions::default(), b"k1", 100).expect("get"),
            SstLookup::Found(Bytes::from_static(b"15"))
        );
        assert_eq!(
            r.get(&ReadOptions::default(), b"k2", 100).expect("get"),
            SstLookup::NotFound
        );
    }

    #[test]
    fn job_subcompaction_parallel_outputs_disjoint_sorted_files() {
        let dir = TempDir::new().expect("tempdir");
        let fs = Arc::new(PosixFs);
        let f1 = write_sst(
            fs.as_ref(),
            dir.path(),
            1,
            &[
                (b"a", 10, ValueType::Put, b"va"),
                (b"c", 10, ValueType::Put, b"vc"),
            ],
            &[],
        );
        let f2 = write_sst(
            fs.as_ref(),
            dir.path(),
            2,
            &[
                (b"b", 10, ValueType::Put, b"vb"),
                (b"d", 10, ValueType::Put, b"vd"),
            ],
            &[],
        );
        let v = Arc::new(
            Version::new(4)
                .apply_edits(&[(0, f1), (0, f2)], &[])
                .expect("apply"),
        );

        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;
        opts.subcompaction_min_size = 1;
        opts.max_subcompactions = 3;

        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        assert!(task.subcompactions.len() >= 2);
        let ctx = make_ctx(dir.path(), fs, opts, Arc::new(AtomicU64::new(20)));
        let out = CompactionJob::new(task, v, ctx).run().expect("run");
        assert!(out.output_files.len() >= 2);
        for w in out.output_files.windows(2) {
            assert!(w[0].largest_user_key() < w[1].smallest_user_key());
        }
    }

    #[test]
    fn job_cleans_orphan_files_on_fault_fs_failure() {
        let dir = TempDir::new().expect("tempdir");
        let posix = Arc::new(PosixFs);
        let f1 = write_sst(
            posix.as_ref(),
            dir.path(),
            1,
            &[(b"a", 10, ValueType::Put, b"va")],
            &[],
        );
        let v = Arc::new(Version::new(4).apply_edits(&[(0, f1)], &[]).expect("apply"));
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;

        let task = CompactionPicker::pick_manual_compaction(
            0,
            &v,
            &opts,
            0,
            1,
            None,
            None,
            &HashSet::new(),
        )
        .expect("manual");

        let fault_fs = Arc::new(FaultFs::new(posix.clone()));
        fault_fs.set_rules(vec![FaultRule::FailOnSync {
            path_prefix: dir.path().to_path_buf(),
        }]);
        let ctx = make_ctx(dir.path(), fault_fs, opts, Arc::new(AtomicU64::new(50)));
        let err = CompactionJob::new(task, v, ctx)
            .run()
            .expect_err("must fail");
        assert!(matches!(err, crate::common::Error::Io(_)));
        assert!(!posix.exists(&sst_path(dir.path(), 50)));
    }

    #[test]
    fn job_range_tombstone_preservation_and_bottommost_drop() {
        let dir = TempDir::new().expect("tempdir");
        let fs = Arc::new(PosixFs);
        let rt = RangeTombstone {
            start: Bytes::from_static(b"a"),
            end: Bytes::from_static(b"z"),
            sequence: 15,
        };
        let f1 = write_sst(
            fs.as_ref(),
            dir.path(),
            1,
            &[(b"m", 10, ValueType::Put, b"dead")],
            &[rt],
        );
        // 有 L2 文件挡住 -> L0 -> L1 非最底层, 必须保留 RangeTombstone 即使点键全被清理
        let f_l2 = write_sst(
            fs.as_ref(),
            dir.path(),
            2,
            &[(b"b", 5, ValueType::Put, b"lower")],
            &[],
        );
        let v = Arc::new(
            Version::new(4)
                .apply_edits(&[(0, f1), (2, f_l2)], &[])
                .expect("apply"),
        );
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;
        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        let ctx = make_ctx(dir.path(), fs.clone(), opts, Arc::new(AtomicU64::new(70)));
        let out = CompactionJob::new(task, v, ctx).run().expect("run");
        assert_eq!(out.output_files.len(), 1);
        assert!(out.output_files[0].has_range_tombstones);
        assert_eq!(out.output_files[0].num_entries, 0);
    }
}
