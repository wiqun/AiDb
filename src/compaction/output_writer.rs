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
    pending_tombstones: Vec<RangeTombstone>,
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
        pending_tombstones: Vec<RangeTombstone>,
    ) -> Self {
        Self {
            db_dir,
            fs,
            builder_opts,
            target_file_size_base,
            next_file_number,
            created_files,
            pending_tombstones,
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

    pub(crate) fn maybe_rotate_for_next_user_key(&mut self, next_user_key: &[u8]) -> Result<()> {
        let should_rotate = self
            .current
            .as_ref()
            .is_some_and(|(_, b)| b.file_size() >= self.target_file_size_base);
        if should_rotate {
            self.flush_tombstones_before(next_user_key)?;
            self.finish_current()?;
        }
        Ok(())
    }

    fn flush_tombstones_before(&mut self, cut: &[u8]) -> Result<()> {
        if self.pending_tombstones.is_empty() {
            return Ok(());
        }
        let drained = std::mem::take(&mut self.pending_tombstones);
        let mut remaining = Vec::new();
        for rt in drained {
            let cut_bytes = (rt.start.as_ref() < cut && rt.end.as_ref() > cut)
                .then(|| bytes::Bytes::copy_from_slice(cut));
            if rt.start.as_ref() < cut {
                let end = cut_bytes.clone().unwrap_or_else(|| rt.end.clone());
                self.ensure_open()?.add_range_tombstone(RangeTombstone {
                    start: rt.start.clone(),
                    end,
                    sequence: rt.sequence,
                })?;
            }
            if rt.end.as_ref() > cut {
                let start = cut_bytes.unwrap_or(rt.start);
                remaining.push(RangeTombstone {
                    start,
                    end: rt.end,
                    sequence: rt.sequence,
                });
            }
        }
        self.pending_tombstones = remaining;
        Ok(())
    }

    fn finish_current(&mut self) -> Result<()> {
        let Some((fnum, builder)) = self.current.take() else {
            return Ok(());
        };
        let out = builder.finish()?;
        self.bytes_written += out.file_size;
        self.output_files
            .push(build_file_meta(fnum, out, "empty compaction SST")?);
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<()> {
        let leftover = std::mem::take(&mut self.pending_tombstones);
        if !leftover.is_empty() {
            let builder = self.ensure_open()?;
            for rt in leftover {
                builder.add_range_tombstone(rt)?;
            }
        }
        self.finish_current()
    }
}

pub fn build_file_meta(
    file_number: u64,
    out: SstBuildOutput,
    empty_msg: &str,
) -> Result<Arc<FileMetaData>> {
    let smallest_key = out
        .smallest_key
        .ok_or_else(|| Error::InvalidState(empty_msg.into()))?;
    let largest_key = out
        .largest_key
        .ok_or_else(|| Error::InvalidState(empty_msg.into()))?;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    use bytes::Bytes;
    use tempfile::TempDir;

    use super::*;
    use crate::common::{PosixFs, ValueType, encode_internal_key};
    use crate::sstable::{SSTableOpenOptions, SSTableReader};

    fn collect_sst_tombstones(
        dir: &std::path::Path,
        fs: &PosixFs,
        files: &[Arc<FileMetaData>],
    ) -> Vec<(Bytes, Bytes, SequenceNumber)> {
        let mut out = Vec::new();
        for (idx, meta) in files.iter().enumerate() {
            if idx > 0 {
                let prev = &files[idx - 1];
                assert!(prev.smallest_user_key() < meta.smallest_user_key());
                assert!(prev.largest_user_key() <= meta.smallest_user_key());
            }
            let path = sst_path(dir, meta.file_number);
            let reader =
                SSTableReader::open(fs, &path, SSTableOpenOptions::default()).expect("open sst");
            for frag in reader.range_tombstones().fragments() {
                out.push((frag.start.clone(), frag.end.clone(), frag.seqs[0]));
            }
        }
        out
    }

    #[test]
    fn rotated_ssts_split_pending_range_tombstones_without_overlap() {
        let dir = TempDir::new().expect("tempdir");
        let fs = PosixFs::new();
        let next_num = AtomicU64::new(1);
        let alloc = || next_num.fetch_add(1, AtomicOrdering::Relaxed);
        let mut created = Vec::new();
        let tombstones = vec![RangeTombstone {
            start: Bytes::from_static(b"k001"),
            end: Bytes::from_static(b"k099"),
            sequence: 50,
        }];
        let mut writer = OutputWriterState::new(
            dir.path(),
            &fs,
            SSTableBuilderOptions::default(),
            128,
            &alloc,
            &mut created,
            tombstones,
        );

        for i in 0..18usize {
            let uk = format!("k{i:03}");
            let ik = encode_internal_key(uk.as_bytes(), 60, ValueType::Put);
            writer
                .maybe_rotate_for_next_user_key(uk.as_bytes())
                .expect("rotate");
            writer.add_entry(&ik, &[b'v'; 40]).expect("add");
        }
        writer.finish().expect("finish");

        assert!(writer.output_files.len() >= 3);
        let merged_tombstones = collect_sst_tombstones(dir.path(), &fs, &writer.output_files);
        assert_eq!(
            merged_tombstones.first().map(|t| t.0.as_ref()),
            Some(&b"k001"[..])
        );
        assert_eq!(
            merged_tombstones.last().map(|t| t.1.as_ref()),
            Some(&b"k099"[..])
        );
        for pair in merged_tombstones.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
            assert_eq!(pair[0].2, 50);
        }
    }
}
