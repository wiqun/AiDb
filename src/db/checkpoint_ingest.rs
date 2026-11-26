//! `Checkpoint` 硬链接目录快照与 `ingest_external_file` 外部 SST 零重写导入.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;

use crate::common::{
    Error, FileSystem, ReadOptions, Result, SequenceNumber, ValueType, encode_internal_key,
    extract_user_key,
};
use crate::db::db_impl::DB;
use crate::db::inner::DbInner;
use crate::db::options::{ColumnFamilyHandle, IngestExternalFileOptions};
use crate::manifest::{FileMetaData, Version, VersionEdit, current_path, manifest_path};
use crate::sstable::{SSTableOpenOptions, SSTableReader, sst_path};
use crate::wal::{scan_wal_files, wal_path};

/// 独立可打开的数据库一致性目录快照构建器.
pub struct Checkpoint;

impl Checkpoint {
    /// 在 `checkpoint_dir` 创建当前 `DB` 的硬链接一致性快照.
    pub fn create(db: &DB, checkpoint_dir: &Path) -> Result<()> {
        let inner = db.inner();
        if inner.fs.exists(checkpoint_dir) {
            return Err(Error::InvalidArgument(format!(
                "checkpoint directory already exists: {}",
                checkpoint_dir.display()
            )));
        }
        inner.fs.create_dir_all(checkpoint_dir)?;

        // 刷盘当前 WAL 并锁定 VersionSet 采集一致性元数据视图
        let active_wal_num = {
            let mut wal_guard = inner.wal.lock();
            if let Some(wal) = wal_guard.as_mut() {
                wal.sync()?;
                Some(wal.active_file_number())
            } else {
                None
            }
        };
        let (live_files, manifest_num, min_log) = {
            let vs = inner.version_set.lock();
            (
                vs.live_file_numbers(),
                vs.manifest_file_number(),
                vs.min_log_number(),
            )
        };

        for fnum in live_files {
            let src = sst_path(&inner.db_dir, fnum);
            let dst = sst_path(checkpoint_dir, fnum);
            link_or_copy(inner.fs.as_ref(), &src, &dst)?;
        }

        // 活跃 MANIFEST 与活跃 WAL 后续仍会被原库追加写入, 必须复制而非硬链接
        let m_name = format!("MANIFEST-{manifest_num:06}");
        let src_m = manifest_path(&inner.db_dir, manifest_num);
        let dst_m = manifest_path(checkpoint_dir, manifest_num);
        copy_file(inner.fs.as_ref(), &src_m, &dst_m)?;

        for wal_meta in scan_wal_files(inner.fs.as_ref(), &inner.db_dir)? {
            if wal_meta.file_number >= min_log {
                let dst_w = wal_path(checkpoint_dir, wal_meta.file_number);
                if active_wal_num == Some(wal_meta.file_number) {
                    copy_file(inner.fs.as_ref(), &wal_meta.path, &dst_w)?;
                } else {
                    link_or_copy(inner.fs.as_ref(), &wal_meta.path, &dst_w)?;
                }
            }
        }

        let cur_dst = current_path(checkpoint_dir);
        let mut wf = inner.fs.create_writable(&cur_dst)?;
        wf.write_all(format!("{m_name}\n").as_bytes())?;
        wf.flush()?;
        wf.sync_all()?;
        inner.fs.sync_dir(checkpoint_dir)?;
        Ok(())
    }
}

/// 零重写导入由 `SstFileWriter` 生成的外部 `seq = 0` SST 文件集合.
pub(crate) fn ingest_external_files(
    db: &DB,
    cf: &ColumnFamilyHandle,
    paths: &[PathBuf],
    opts: IngestExternalFileOptions,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let inner = db.inner();
    if let Some(bg_err) = inner.get_bg_error() {
        return Err(bg_err);
    }
    let cf_data = inner
        .get_cf_data(cf.id())
        .filter(|c| !c.is_dropped())
        .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;

    // 1. 预校验全部外部 SST 文件并读取边界
    let mut staged = Vec::with_capacity(paths.len());
    for p in paths {
        let reader = SSTableReader::open(
            inner.fs.as_ref(),
            p,
            SSTableOpenOptions {
                verify_checksums: true,
                ..SSTableOpenOptions::default()
            },
        )?;
        let (min_uk, max_uk) = read_sst_user_bounds(&reader)?;
        staged.push((p.clone(), reader, min_uk, max_uk));
    }

    // 2. 若与 MemTable / ImmutableMemTable 键范围重叠, 按需 Flush 或拒绝
    let sv = cf_data.load_super_version();
    let overlaps_mem = staged
        .iter()
        .any(|(_, _, min_k, max_k)| memtables_overlap(&sv, min_k, max_k));
    if overlaps_mem {
        if opts.allow_blocking_flush {
            db.flush_cf(cf)?;
        } else {
            return Err(Error::InvalidState(
                "external SST overlaps active/immutable MemTable and allow_blocking_flush=false"
                    .into(),
            ));
        }
    }

    // 3. 硬链接/复制为数据库新文件编号的 SST
    let mut prepared: Vec<(u64, PathBuf, Arc<FileMetaData>)> = Vec::with_capacity(staged.len());
    for (src_path, reader, min_uk, max_uk) in &staged {
        let fnum = inner.version_set.lock().alloc_file_number();
        let dst_path = sst_path(&inner.db_dir, fnum);
        if let Err(e) = link_or_copy(inner.fs.as_ref(), src_path, &dst_path) {
            for (_, p, _) in &prepared {
                let _ = inner.fs.remove_file(p);
            }
            return Err(e);
        }
        let props = reader.properties().clone();
        let meta = FileMetaData {
            file_number: fnum,
            file_size: reader.file_size(),
            smallest_key: Bytes::from(encode_internal_key(min_uk, 0, ValueType::Put)),
            largest_key: Bytes::from(encode_internal_key(max_uk, 0, ValueType::Put)),
            num_entries: props.num_entries,
            num_deletions: props.num_deletions,
            num_range_deletions: props.num_range_deletions,
            num_merge_operands: props.num_merges,
            creation_time_secs: props.creation_time,
            global_seqno: 0,
            has_range_tombstones: props.num_range_deletions > 0,
        };
        prepared.push((fnum, dst_path, Arc::new(meta)));
    }

    // 4. 经 WriteThread 串行分配唯一 global_seqno 并原子提交 VersionEdit
    let mut assigned_seq = 0u64;
    let res = inner.write_thread.submit(Vec::new(), false, true, |slots| {
        let seq = inner.next_seq.fetch_add(1, Ordering::Relaxed);
        assigned_seq = seq;

        let mut edit = VersionEdit {
            last_sequence: Some(seq),
            ..Default::default()
        };
        let mut adds = Vec::with_capacity(prepared.len());
        let cur_version = Arc::clone(&cf_data.load_super_version().version);

        for (_, _, meta) in &prepared {
            let mut m = (**meta).clone();
            if opts.allow_global_seqno {
                m.global_seqno = seq;
                m.smallest_key = Bytes::from(encode_internal_key(
                    m.smallest_user_key(),
                    seq,
                    ValueType::Put,
                ));
                m.largest_key = Bytes::from(encode_internal_key(
                    m.largest_user_key(),
                    seq,
                    ValueType::Put,
                ));
            }
            let target_level = pick_ingest_level(&cur_version, &m);
            let arc_m = Arc::new(m);
            edit.added_files
                .push((cf.id(), target_level, Arc::clone(&arc_m)));
            adds.push((target_level, arc_m));
        }

        inner.version_set.lock().log_and_apply(edit)?;
        {
            let mut st = cf_data.state.lock();
            st.version = Arc::new(st.version.apply_edits(&adds, &[])?);
            cf_data.install_super_version_locked(&mut st);
        }
        advance_committed_seq(inner, seq);
        Ok(slots.iter().map(|_| Ok(())).collect())
    });

    if let Err(e) = res {
        for (_, dst_path, _) in &prepared {
            let _ = inner.fs.remove_file(dst_path);
        }
        return Err(e);
    }

    if opts.move_files {
        for (src_path, _, _, _) in &staged {
            let _ = inner.fs.remove_file(src_path);
        }
    }
    let _ = assigned_seq;
    Ok(())
}

fn advance_committed_seq(inner: &DbInner, target: SequenceNumber) {
    let mut cur = inner.committed_seq.load(Ordering::Acquire);
    while cur < target {
        match inner.committed_seq.compare_exchange_weak(
            cur,
            target,
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn read_sst_user_bounds(reader: &Arc<SSTableReader>) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut iter = reader.iter(ReadOptions::default());
    iter.seek_to_first();
    if !iter.valid() {
        iter.status()?;
        return Err(Error::InvalidArgument("cannot ingest empty SST".into()));
    }
    let min_uk = extract_user_key(iter.key()).to_vec();
    iter.seek_to_last();
    iter.status()?;
    let max_uk = extract_user_key(iter.key()).to_vec();
    Ok((min_uk, max_uk))
}

fn memtables_overlap(
    sv: &crate::db::super_version::SuperVersion,
    min_k: &[u8],
    max_k: &[u8],
) -> bool {
    let mut active_it = sv.active_mem.iter();
    active_it.seek_to_first();
    if active_it.valid() {
        let mut it = sv.active_mem.iter();
        let start = encode_internal_key(min_k, u64::MAX >> 8, ValueType::Put);
        it.seek(&start);
        if it.valid() && extract_user_key(it.key()) <= max_k {
            return true;
        }
    }
    for imm in &sv.imm_mems {
        let mut it = imm.iter();
        let start = encode_internal_key(min_k, u64::MAX >> 8, ValueType::Put);
        it.seek(&start);
        if it.valid() && extract_user_key(it.key()) <= max_k {
            return true;
        }
    }
    false
}

fn pick_ingest_level(version: &Version, meta: &FileMetaData) -> usize {
    let min_k = meta.smallest_user_key();
    let max_k = meta.largest_user_key();
    let l0_overlaps = version
        .level(0)
        .iter()
        .any(|f| f.largest_user_key() >= min_k && f.smallest_user_key() <= max_k);
    if l0_overlaps {
        return 0;
    }
    let mut target = 0usize;
    for lvl in 1..version.max_levels() {
        let overlaps = version
            .level(lvl)
            .iter()
            .any(|f| f.largest_user_key() >= min_k && f.smallest_user_key() <= max_k);
        if overlaps {
            break;
        }
        target = lvl;
    }
    target
}

fn link_or_copy(fs: &dyn FileSystem, src: &Path, dst: &Path) -> Result<()> {
    if fs.hard_link(src, dst).is_ok() {
        return Ok(());
    }
    copy_file(fs, src, dst)
}

fn copy_file(fs: &dyn FileSystem, src: &Path, dst: &Path) -> Result<()> {
    let mut reader = fs.open_sequential(src)?;
    let mut wf = fs.create_writable(dst)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        wf.write_all(&buf[..n])?;
    }
    wf.flush()?;
    wf.sync_all()
}

use crate::common::InternalIterator;
