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
        let _gc_guard = inner.disable_file_deletions();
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
        let fnum = inner.alloc_file_number();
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

    // 4. 经 WriteThread 独占屏障串行分配唯一 global_seqno 并原子提交 VersionEdit
    let mut assigned_seq = 0u64;
    let res = inner.write_thread.run_exclusive(|| {
        let seq = inner.next_seq.fetch_add(1, Ordering::Relaxed);
        assigned_seq = seq;

        let mut edit = VersionEdit {
            last_sequence: Some(seq),
            ..Default::default()
        };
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
            edit.added_files.push((cf.id(), target_level, Arc::new(m)));
        }

        {
            let mut vs = inner.version_set.lock();
            vs.log_and_apply(edit)?;
            let canonical_ver = vs.current_version(cf.id())?;
            let mut st = cf_data.state.lock();
            st.version = canonical_ver;
            cf_data.install_super_version_locked(&mut st);
        }
        advance_committed_seq(inner, seq);
        Ok(())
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
    let _ = inner
        .committed_seq
        .try_update(Ordering::Release, Ordering::Relaxed, |cur| {
            if cur < target { Some(target) } else { None }
        });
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
use crate::db::background::gc_obsolete_files;

/// 卸载 `cf` 的 `L1+` 中严格完全落入 `[begin_key, end_key)` 且无 `RangeTombstone` 的未压实 `SSTable`.
pub(crate) fn delete_files_in_range(
    db: &DB,
    cf: &ColumnFamilyHandle,
    begin_key: &[u8],
    end_key: &[u8],
) -> Result<usize> {
    let inner = db.inner();
    if let Some(bg_err) = inner.get_bg_error() {
        return Err(bg_err);
    }
    let cf_data = inner
        .get_cf_data(cf.id())
        .filter(|c| !c.is_dropped())
        .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
    if begin_key >= end_key {
        return Ok(0);
    }

    let (deleted_files, deleted_nums) = {
        let mut vs = inner.version_set.lock();
        let busy = inner.compacting_files.lock();
        let cur_ver = vs.current_version(cf.id())?;
        let mut edits = Vec::new();
        let mut nums = Vec::new();
        for lvl in 1..cur_ver.max_levels() {
            for f in cur_ver.level(lvl) {
                if !busy.contains(&f.file_number)
                    && !f.has_range_tombstones
                    && f.smallest_user_key() >= begin_key
                    && f.largest_user_key() < end_key
                {
                    edits.push((cf.id(), lvl, f.file_number));
                    nums.push(f.file_number);
                }
            }
        }
        if !edits.is_empty() {
            vs.log_and_apply(VersionEdit {
                deleted_files: edits,
                ..Default::default()
            })?;
            let canonical_ver = vs.current_version(cf.id())?;
            let mut st = cf_data.state.lock();
            st.version = canonical_ver;
            cf_data.install_super_version_locked(&mut st);
        }
        (nums.len(), nums)
    };

    if !deleted_nums.is_empty() {
        inner.mark_obsolete_ssts(deleted_nums);
    }
    gc_obsolete_files(inner);
    Ok(deleted_files)
}

#[cfg(test)]
mod range_unload_tests {
    use tempfile::TempDir;

    use crate::{
        ColumnFamilyOptions, DB, DbOptions, Error, IngestExternalFileOptions, ReadOptions,
        SSTableBuilderOptions, SstFileWriter, WriteOptions,
    };

    fn count_sst_files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sst"))
            .count()
    }

    fn write_sst(path: &std::path::Path, entries: &[(&[u8], &[u8])]) {
        let fs = crate::PosixFs::new();
        let mut w = SstFileWriter::open(&fs, path, SSTableBuilderOptions::default()).unwrap();
        for (k, v) in entries {
            w.put(k, v).unwrap();
        }
        w.finish().unwrap();
    }

    #[test]
    fn delete_files_in_range_cf_unloads_strictly_contained_l1_and_guards_boundaries() {
        let dir = TempDir::new().unwrap();
        let sst_dir = TempDir::new().unwrap();
        let db = DB::open(dir.path(), DbOptions::default()).unwrap();
        let cf = db.default_cf_handle();

        // 构造互不重叠的 L1+ 外部 SST:
        // f1: [k01, k02] (跨 begin=k02 边界, 不得卸载)
        // f2: [k03, k05] (严格落入 [k02, k08), 应卸载)
        // f3: [k06, k08] (largest_user_key == end=k08, 半开区间不得卸载)
        let p1 = sst_dir.path().join("f1.sst");
        let p2 = sst_dir.path().join("f2.sst");
        let p3 = sst_dir.path().join("f3.sst");
        write_sst(&p1, &[(b"k01", b"v1"), (b"k02", b"v2")]);
        write_sst(&p2, &[(b"k03", b"v3"), (b"k05", b"v5")]);
        write_sst(&p3, &[(b"k06", b"v6"), (b"k08", b"v8")]);
        db.ingest_external_file(&cf, &[p1, p2, p3], IngestExternalFileOptions::default())
            .unwrap();

        // 再构造 L0 文件覆盖 [k04, k04] (L0 不得卸载)
        db.put(&WriteOptions::default(), b"k04", b"v4_l0").unwrap();
        db.flush().unwrap();

        assert_eq!(count_sst_files(dir.path()), 4);
        assert_eq!(db.delete_files_in_range_cf(&cf, b"k08", b"k02").unwrap(), 0);

        // 持有活跃 DBIterator 时卸载 f2
        let mut iter = db.iter(ReadOptions::default()).unwrap();
        iter.seek_to_first();
        assert!(iter.valid());

        let removed = db.delete_files_in_range_cf(&cf, b"k02", b"k08").unwrap();
        assert_eq!(removed, 1);

        // 活跃迭代器仍可完整遍历而不崩溃
        let mut seen = Vec::new();
        while iter.valid() {
            seen.push(iter.key().to_vec());
            iter.next();
        }
        iter.status().unwrap();
        assert!(seen.contains(&b"k03".to_vec()));
        drop(iter);

        // Drop 迭代器后触发一次空范围卸载/GC 即可清理旧文件
        let _ = db.delete_files_in_range_cf(&cf, b"k02", b"k08").unwrap();
        assert_eq!(count_sst_files(dir.path()), 3);

        // L1 仅 f2 被移除, f1/f3 与 L0 完好
        assert_eq!(
            db.get(&ReadOptions::default(), b"k02").unwrap(),
            Some(b"v2".to_vec())
        );
        assert_eq!(db.get(&ReadOptions::default(), b"k03").unwrap(), None);
        assert_eq!(
            db.get(&ReadOptions::default(), b"k04").unwrap(),
            Some(b"v4_l0".to_vec())
        );
        assert_eq!(
            db.get(&ReadOptions::default(), b"k08").unwrap(),
            Some(b"v8".to_vec())
        );

        // 已删除 CF 报错
        let cf2 = db
            .create_column_family("temp", ColumnFamilyOptions::default())
            .unwrap();
        db.drop_column_family(&cf2).unwrap();
        assert!(matches!(
            db.delete_files_in_range_cf(&cf2, b"a", b"z"),
            Err(Error::ColumnFamilyDropped(_))
        ));
    }

    #[test]
    fn delete_files_in_range_cf_preserves_sst_with_range_tombstone() {
        let dir = TempDir::new().unwrap();
        let db = DB::open(dir.path(), DbOptions::default()).unwrap();
        let cf = db.default_cf_handle();

        db.put(&WriteOptions::default(), b"a1", b"v1").unwrap();
        db.put(&WriteOptions::default(), b"k2", b"v2").unwrap();
        db.flush().unwrap();
        let _snap = db.snapshot();

        db.put(&WriteOptions::default(), b"z9", b"v9").unwrap();
        db.delete_range(&WriteOptions::default(), b"k1", b"k9")
            .unwrap();
        db.flush().unwrap();
        db.compact_range(None, None).unwrap();

        let removed = db.delete_files_in_range_cf(&cf, b"a0", b"zz").unwrap();
        assert_eq!(removed, 0);
        assert_eq!(db.get(&ReadOptions::default(), b"k2").unwrap(), None);
        assert_eq!(
            db.get(&ReadOptions::default(), b"a1").unwrap(),
            Some(b"v1".to_vec())
        );
    }
}
