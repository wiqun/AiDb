//! Compaction 输出 SST 切分写入器与 `RangeTombstone` 裁切辅助.

use std::cmp::Ordering;
use std::sync::Arc;

use crate::common::{ColumnFamilyOptions, Error, RangeTombstone, Result, SequenceNumber};
use crate::compaction::picker::SubcompactionRange;
use crate::manifest::FileMetaData;
use crate::sstable::{SSTableBuilder, SSTableBuilderOptions, SstBuildOutput, sst_path};

pub(crate) fn single_full_range() -> Vec<SubcompactionRange> {
    vec![SubcompactionRange {
        start: None,
        end: None,
    }]
}

pub(crate) fn plan_subcompactions(
    inputs: &[Arc<FileMetaData>],
    out_files: &[Arc<FileMetaData>],
    opts: &ColumnFamilyOptions,
) -> Vec<SubcompactionRange> {
    let total_bytes: u64 = inputs
        .iter()
        .chain(out_files.iter())
        .map(|f| f.file_size)
        .sum();
    if opts.max_subcompactions <= 1 || total_bytes < opts.subcompaction_min_size {
        return single_full_range();
    }

    let mut boundaries: Vec<Vec<u8>> = inputs
        .iter()
        .chain(out_files.iter())
        .flat_map(|f| {
            [
                f.smallest_user_key().to_vec(),
                f.largest_user_key().to_vec(),
            ]
        })
        .collect();
    boundaries.sort();
    boundaries.dedup();
    if boundaries.len() < 3 {
        return single_full_range();
    }

    let inner = &boundaries[1..boundaries.len() - 1];
    let target_parts = opts.max_subcompactions.min(inner.len() + 1);
    if target_parts <= 1 {
        return single_full_range();
    }

    let mut splits = Vec::with_capacity(target_parts - 1);
    for i in 1..target_parts {
        let cand = bytes::Bytes::from(inner[(i * inner.len()) / target_parts].clone());
        if splits.last().is_none_or(|prev: &bytes::Bytes| prev < &cand) {
            splits.push(cand);
        }
    }
    if splits.is_empty() {
        return single_full_range();
    }

    let mut ranges = Vec::with_capacity(splits.len() + 1);
    let mut prev: Option<bytes::Bytes> = None;
    for split in splits {
        ranges.push(SubcompactionRange {
            start: prev,
            end: Some(split.clone()),
        });
        prev = Some(split);
    }
    ranges.push(SubcompactionRange {
        start: prev,
        end: None,
    });
    ranges
}

pub(crate) struct OutputWriterState<'a> {
    pub(crate) db_dir: &'a std::path::Path,
    pub(crate) fs: &'a dyn crate::common::FileSystem,
    pub(crate) builder_opts: SSTableBuilderOptions,
    pub(crate) target_file_size_base: u64,
    pub(crate) next_file_number: &'a dyn Fn() -> u64,
    pub(crate) created_files: &'a mut Vec<u64>,
    current: Option<(u64, SSTableBuilder)>,
    pub(crate) output_files: Vec<Arc<FileMetaData>>,
    pub(crate) bytes_written: u64,
}

impl<'a> OutputWriterState<'a> {
    pub(crate) fn new(
        db_dir: &'a std::path::Path,
        fs: &'a dyn crate::common::FileSystem,
        builder_opts: SSTableBuilderOptions,
        target_file_size_base: u64,
        next_file_number: &'a dyn Fn() -> u64,
        created_files: &'a mut Vec<u64>,
    ) -> Self {
        Self {
            db_dir,
            fs,
            builder_opts,
            target_file_size_base,
            next_file_number,
            created_files,
            current: None,
            output_files: Vec::new(),
            bytes_written: 0,
        }
    }

    fn ensure_open(&mut self) -> Result<&mut SSTableBuilder> {
        if self.current.is_none() {
            let fnum = (self.next_file_number)();
            let path = sst_path(self.db_dir, fnum);
            let writer = self.fs.create_writable(&path)?;
            let builder = SSTableBuilder::new(writer, self.builder_opts.clone())?;
            self.created_files.push(fnum);
            self.current = Some((fnum, builder));
        }
        match self.current.as_mut() {
            Some((_, b)) => Ok(b),
            None => Err(Error::InvalidState("missing SSTableBuilder".into())),
        }
    }

    pub(crate) fn add_entry(&mut self, internal_key: &[u8], value: &[u8]) -> Result<()> {
        self.ensure_open()?.add(internal_key, value)
    }

    pub(crate) fn maybe_rotate_for_next_user_key(&mut self) -> Result<()> {
        let should_rotate = self
            .current
            .as_ref()
            .is_some_and(|(_, b)| b.file_size() >= self.target_file_size_base);
        if should_rotate {
            self.finish_current()?;
        }
        Ok(())
    }

    fn finish_current(&mut self) -> Result<()> {
        let Some((fnum, builder)) = self.current.take() else {
            return Ok(());
        };
        let out = builder.finish()?;
        self.bytes_written += out.file_size;
        self.output_files.push(build_file_meta(fnum, out)?);
        Ok(())
    }

    pub(crate) fn finish_with_tombstones(&mut self, kept: &[RangeTombstone]) -> Result<()> {
        if !kept.is_empty() {
            let builder = self.ensure_open()?;
            for rt in kept {
                builder.add_range_tombstone(rt.clone())?;
            }
        }
        self.finish_current()
    }
}

pub(crate) fn build_file_meta(file_number: u64, out: SstBuildOutput) -> Result<Arc<FileMetaData>> {
    let smallest_key = out
        .smallest_key
        .ok_or_else(|| Error::InvalidState("empty compaction SST".into()))?;
    let largest_key = out
        .largest_key
        .ok_or_else(|| Error::InvalidState("empty compaction SST".into()))?;
    Ok(Arc::new(FileMetaData {
        file_number,
        file_size: out.file_size,
        smallest_key,
        largest_key,
        num_entries: out.properties.num_entries,
        num_deletions: out.properties.num_deletions,
        num_range_deletions: out.properties.num_range_deletions,
        num_merge_operands: out.properties.num_merges,
        creation_time_secs: out.properties.creation_time,
        global_seqno: 0,
        has_range_tombstones: out.properties.num_range_deletions > 0,
    }))
}

pub(crate) fn clip_kept_tombstones(
    tombstones: &[RangeTombstone],
    range: &SubcompactionRange,
    is_bottommost: bool,
    earliest_snap: SequenceNumber,
) -> Vec<RangeTombstone> {
    let mut kept = Vec::new();
    for rt in tombstones {
        if is_bottommost && rt.sequence <= earliest_snap {
            continue;
        }
        let start = match &range.start {
            Some(s) if s.as_ref() > rt.start.as_ref() => s.clone(),
            _ => rt.start.clone(),
        };
        let end = match &range.end {
            Some(e) if e.as_ref() < rt.end.as_ref() => e.clone(),
            _ => rt.end.clone(),
        };
        if start.cmp(&end) == Ordering::Less {
            kept.push(RangeTombstone {
                start,
                end,
                sequence: rt.sequence,
            });
        }
    }
    kept
}
