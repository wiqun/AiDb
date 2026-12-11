//! `VersionSet`: 批量原子 `MANIFEST` 持久化, `CURRENT` 原子切换与严格恢复.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::common::{
    Error, FileSystem, LogFrameReader, LogFrameWriter, ReadFrameOutcome, Result, SEQUENCE_LIMIT,
    SequenceNumber, WritableFile,
};
use crate::manifest::edit::{CreateColumnFamilyEdit, VersionEdit};
use crate::manifest::version::{ColumnFamilyMeta, DEFAULT_CF_ID, DEFAULT_CF_NAME, Version};

const CURRENT_FILENAME: &str = "CURRENT";
const CURRENT_TMP_FILENAME: &str = "CURRENT.tmp";
const MANIFEST_PREFIX: &str = "MANIFEST-";

/// 生成 `MANIFEST-{file_number:06}` 路径.
pub fn manifest_path(dir: &Path, file_number: u64) -> PathBuf {
    dir.join(format!("{MANIFEST_PREFIX}{file_number:06}"))
}

/// 从文件名解析 `MANIFEST` 编号.
pub fn parse_manifest_filename(filename: &str) -> Option<u64> {
    let num_str = filename.strip_prefix(MANIFEST_PREFIX)?;
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num_str.parse::<u64>().ok()
}

pub fn current_path(dir: &Path) -> PathBuf {
    dir.join(CURRENT_FILENAME)
}

pub fn current_exists(fs: &dyn FileSystem, dir: &Path) -> bool {
    fs.exists(&current_path(dir))
}

/// `VersionSet` 配置.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestConfig {
    pub max_manifest_size: usize,
    pub default_max_levels: usize,
    pub use_fsync: bool,
}

impl Default for ManifestConfig {
    fn default() -> Self {
        Self {
            max_manifest_size: 64 * 1024 * 1024,
            default_max_levels: 7,
            use_fsync: false,
        }
    }
}

/// 多列族元数据集合与 `MANIFEST` 持久化协调器.
pub struct VersionSet {
    fs: Arc<dyn FileSystem>,
    dir: PathBuf,
    config: ManifestConfig,
    cfs: BTreeMap<u32, ColumnFamilyMeta>,
    next_file_number: Arc<AtomicU64>,
    next_cf_id: AtomicU32,
    last_sequence: SequenceNumber,
    prev_log_number: u64,
    manifest_file_number: u64,
    writer: LogFrameWriter<Box<dyn WritableFile>>,
}

impl VersionSet {
    /// 初始化全新数据库的 `MANIFEST-000001` 与 `CURRENT`.
    pub fn create_new(fs: Arc<dyn FileSystem>, dir: &Path, config: ManifestConfig) -> Result<Self> {
        if config.default_max_levels < 2 {
            return Err(Error::InvalidArgument(
                "default_max_levels must be >= 2".into(),
            ));
        }
        fs.create_dir_all(dir)?;

        let manifest_num = 1u64;
        let m_path = manifest_path(dir, manifest_num);
        let wf = fs.create_writable(&m_path)?;
        let mut writer = LogFrameWriter::new(wf);

        let initial_edit = VersionEdit {
            next_file_number: Some(2),
            last_sequence: Some(0),
            created_cfs: vec![CreateColumnFamilyEdit {
                cf_id: DEFAULT_CF_ID,
                name: DEFAULT_CF_NAME.into(),
                max_levels: config.default_max_levels,
            }],
            ..Default::default()
        };
        let encoded = initial_edit.encode()?;
        writer.add_record(&encoded)?;
        writer.inner_mut().flush()?;
        writer.inner_mut().sync_all()?;

        write_current_atomic(fs.as_ref(), dir, manifest_num)?;

        let mut cfs = BTreeMap::new();
        cfs.insert(
            DEFAULT_CF_ID,
            ColumnFamilyMeta {
                id: DEFAULT_CF_ID,
                name: DEFAULT_CF_NAME.into(),
                max_levels: config.default_max_levels,
                log_number: 0,
                flushed_seq: 0,
                dropped: false,
                version: Arc::new(Version::new(config.default_max_levels)),
            },
        );

        Ok(Self {
            fs,
            dir: dir.to_path_buf(),
            config,
            cfs,
            next_file_number: Arc::new(AtomicU64::new(2)),
            next_cf_id: AtomicU32::new(1),
            last_sequence: 0,
            prev_log_number: 0,
            manifest_file_number: manifest_num,
            writer,
        })
    }

    /// 从 `CURRENT` 与活跃 `MANIFEST` 严格恢复 (`CURRENT` 缺失或损坏硬报错).
    pub fn recover(fs: Arc<dyn FileSystem>, dir: &Path, config: ManifestConfig) -> Result<Self> {
        let cur_name = read_current_name(fs.as_ref(), dir)?;
        let manifest_num = parse_manifest_filename(&cur_name)
            .ok_or_else(|| Error::Corruption(format!("invalid CURRENT target: {cur_name}")))?;
        let m_path = manifest_path(dir, manifest_num);
        if !fs.exists(&m_path) {
            return Err(Error::Corruption(format!(
                "manifest file missing: {cur_name}"
            )));
        }

        let mut state = ReplayState::default();
        let truncated_offset = replay_manifest_file(fs.as_ref(), &m_path, &mut state)?;
        if !state.cfs.get(&DEFAULT_CF_ID).is_some_and(|cf| !cf.dropped) {
            return Err(Error::Corruption("missing default column family".into()));
        }

        let mut wf = fs.open_append(&m_path)?;
        let initial_offset = if let Some(valid_off) = truncated_offset {
            wf.truncate(valid_off)?;
            wf.sync_all()?;
            valid_off
        } else {
            fs.metadata_len(&m_path)?
        };

        let next_file = state.next_file_number.max(manifest_num + 1).max(2);
        let max_cf_id = state.cfs.keys().copied().max().unwrap_or(0);

        Ok(Self {
            fs,
            dir: dir.to_path_buf(),
            config,
            cfs: state.cfs,
            next_file_number: Arc::new(AtomicU64::new(next_file)),
            next_cf_id: AtomicU32::new(max_cf_id.saturating_add(1)),
            last_sequence: state.last_sequence,
            prev_log_number: state.prev_log_number,
            manifest_file_number: manifest_num,
            writer: LogFrameWriter::with_offset(wf, initial_offset),
        })
    }

    pub fn log_and_apply(&mut self, edit: VersionEdit) -> Result<()> {
        self.log_and_apply_batch(&[edit])
    }

    /// 合并批量编辑为单条 `LogRecord`: 先预校验并构建新状态 -> 单次落盘刷盘 -> 再原子发布内存态.
    pub fn log_and_apply_batch(&mut self, edits: &[VersionEdit]) -> Result<()> {
        let mut combined = VersionEdit::default();
        for e in edits {
            combined.merge_from(e);
        }
        if combined.is_empty() {
            return Ok(());
        }

        let mut next_cfs = self.cfs.clone();
        let mut next_last_seq = self.last_sequence;
        let mut next_prev_log = self.prev_log_number;
        let mut next_file_hint = self.next_file_number.load(Ordering::Relaxed);
        apply_edit_to_map(
            &mut next_cfs,
            &mut next_last_seq,
            &mut next_prev_log,
            &mut next_file_hint,
            &combined,
        )?;

        if combined.next_file_number.is_none() {
            combined.next_file_number = Some(next_file_hint);
        }
        let encoded = combined.encode()?;
        self.writer.add_record(&encoded)?;
        self.writer.inner_mut().flush()?;
        if self.config.use_fsync {
            self.writer.inner_mut().sync_all()?;
        } else {
            self.writer.inner_mut().sync_data()?;
        }

        self.cfs = next_cfs;
        self.last_sequence = next_last_seq;
        self.prev_log_number = next_prev_log;
        self.next_file_number
            .fetch_max(next_file_hint, Ordering::Relaxed);
        if let Some(max_new_cf) = combined.created_cfs.iter().map(|c| c.cf_id).max() {
            self.next_cf_id
                .fetch_max(max_new_cf.saturating_add(1), Ordering::Relaxed);
        }

        if self.writer.total_bytes_written() as usize >= self.config.max_manifest_size {
            self.rotate_manifest()?;
        }
        Ok(())
    }

    /// 写出全量快照至新 `MANIFEST` 并原子切换 `CURRENT`.
    pub fn rotate_manifest(&mut self) -> Result<()> {
        let new_num = self.alloc_file_number();
        let new_path = manifest_path(&self.dir, new_num);
        let snapshot = self.build_snapshot_edit();
        let encoded = snapshot.encode()?;

        let wf = self.fs.create_writable(&new_path)?;
        let mut new_writer = LogFrameWriter::new(wf);
        new_writer.add_record(&encoded)?;
        new_writer.inner_mut().flush()?;
        new_writer.inner_mut().sync_all()?;

        write_current_atomic(self.fs.as_ref(), &self.dir, new_num)?;

        let old_num = self.manifest_file_number;
        self.manifest_file_number = new_num;
        self.writer = new_writer;

        let old_path = manifest_path(&self.dir, old_num);
        if old_num != new_num && self.fs.exists(&old_path) {
            let _ = self.fs.remove_file(&old_path);
        }
        Ok(())
    }

    fn build_snapshot_edit(&self) -> VersionEdit {
        let mut snap = VersionEdit {
            next_file_number: Some(self.next_file_number.load(Ordering::Relaxed)),
            last_sequence: Some(self.last_sequence),
            prev_log_number: Some(self.prev_log_number),
            ..Default::default()
        };
        for cf in self.cfs.values().filter(|c| !c.dropped) {
            snap.created_cfs.push(CreateColumnFamilyEdit {
                cf_id: cf.id,
                name: cf.name.clone(),
                max_levels: cf.max_levels,
            });
            if cf.log_number > 0 {
                snap.cf_log_numbers.push((cf.id, cf.log_number));
            }
            if cf.flushed_seq > 0 {
                snap.cf_flushed_seqs.push((cf.id, cf.flushed_seq));
            }
            for level in 0..cf.version.max_levels() {
                for file in cf.version.level(level) {
                    snap.added_files.push((cf.id, level, Arc::clone(file)));
                }
            }
        }
        snap
    }

    pub fn next_file_number_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.next_file_number)
    }

    pub fn alloc_file_number(&self) -> u64 {
        self.next_file_number.fetch_add(1, Ordering::Relaxed)
    }

    pub fn advance_next_file_number(&self, min_next: u64) {
        self.next_file_number.fetch_max(min_next, Ordering::Relaxed);
    }

    pub fn alloc_cf_id(&self) -> u32 {
        self.next_cf_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn current_version(&self, cf_id: u32) -> Result<Arc<Version>> {
        let Some(cf) = self.cfs.get(&cf_id) else {
            return Err(Error::ColumnFamilyDropped(cf_id));
        };
        if cf.dropped {
            return Err(Error::ColumnFamilyDropped(cf_id));
        }
        Ok(Arc::clone(&cf.version))
    }

    pub fn cf_meta(&self, cf_id: u32) -> Option<&ColumnFamilyMeta> {
        self.cfs.get(&cf_id)
    }

    pub fn live_column_families(&self) -> Vec<&ColumnFamilyMeta> {
        self.cfs.values().filter(|c| !c.dropped).collect()
    }

    /// 返回全部存活列族的最小 `log_number` (供安全 WAL 回收).
    pub fn min_log_number(&self) -> u64 {
        self.cfs
            .values()
            .filter(|c| !c.dropped)
            .map(|c| c.log_number)
            .min()
            .unwrap_or(0)
    }

    /// 返回钉住最老 WAL 的冷列族 `(cf_id, log_number)`.
    pub fn coldest_cf_for_wal(&self) -> Option<(u32, u64)> {
        self.cfs
            .values()
            .filter(|c| !c.dropped)
            .min_by_key(|c| (c.log_number, c.id))
            .map(|c| (c.id, c.log_number))
    }

    /// 返回全库存活 `SSTable` 文件编号集合.
    pub fn live_file_numbers(&self) -> HashSet<u64> {
        let mut set = HashSet::new();
        for cf in self.cfs.values().filter(|c| !c.dropped) {
            for lvl in 0..cf.version.max_levels() {
                for f in cf.version.level(lvl) {
                    set.insert(f.file_number);
                }
            }
        }
        set
    }

    pub fn last_sequence(&self) -> SequenceNumber {
        self.last_sequence
    }

    pub fn manifest_file_number(&self) -> u64 {
        self.manifest_file_number
    }
}

#[derive(Default)]
struct ReplayState {
    cfs: BTreeMap<u32, ColumnFamilyMeta>,
    next_file_number: u64,
    last_sequence: SequenceNumber,
    prev_log_number: u64,
}

fn replay_manifest_file(
    fs: &dyn FileSystem,
    m_path: &Path,
    state: &mut ReplayState,
) -> Result<Option<u64>> {
    let sf = fs.open_sequential(m_path)?;
    let mut reader = LogFrameReader::new(sf);
    loop {
        match reader.read_record()? {
            ReadFrameOutcome::Record(bytes) => {
                let edit = VersionEdit::decode(&bytes)?;
                apply_edit_to_map(
                    &mut state.cfs,
                    &mut state.last_sequence,
                    &mut state.prev_log_number,
                    &mut state.next_file_number,
                    &edit,
                )?;
            }
            ReadFrameOutcome::Eof => return Ok(None),
            ReadFrameOutcome::TruncatedTail { valid_offset } => return Ok(Some(valid_offset)),
        }
    }
}

fn read_current_name(fs: &dyn FileSystem, dir: &Path) -> Result<String> {
    let cur = current_path(dir);
    if !fs.exists(&cur) {
        return Err(Error::Corruption("CURRENT file missing".into()));
    }
    let len = fs.metadata_len(&cur)?;
    if len == 0 || len > 256 {
        return Err(Error::Corruption("invalid CURRENT file length".into()));
    }
    let mut sf = fs.open_sequential(&cur)?;
    let mut buf = vec![0u8; len as usize];
    let mut read_total = 0;
    while read_total < buf.len() {
        let n = sf.read(&mut buf[read_total..])?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    let text = String::from_utf8(buf[..read_total].to_vec())
        .map_err(|_| Error::Corruption("CURRENT file is not valid UTF-8".into()))?;
    Ok(text.trim().to_string())
}

fn write_current_atomic(fs: &dyn FileSystem, dir: &Path, manifest_num: u64) -> Result<()> {
    let tmp_path = dir.join(CURRENT_TMP_FILENAME);
    let cur_path = current_path(dir);
    let content = format!("{MANIFEST_PREFIX}{manifest_num:06}\n");

    let mut wf = fs.create_writable(&tmp_path)?;
    wf.write_all(content.as_bytes())?;
    wf.flush()?;
    wf.sync_all()?;
    drop(wf);

    fs.rename(&tmp_path, &cur_path)?;
    fs.sync_dir(dir)?;
    Ok(())
}

fn apply_edit_to_map(
    cfs: &mut BTreeMap<u32, ColumnFamilyMeta>,
    last_seq: &mut SequenceNumber,
    prev_log: &mut u64,
    next_file: &mut u64,
    edit: &VersionEdit,
) -> Result<()> {
    if let Some(n) = edit.next_file_number {
        *next_file = (*next_file).max(n);
    }
    if let Some(s) = edit.last_sequence {
        if s >= SEQUENCE_LIMIT {
            return Err(Error::InvalidState("sequence overflows 2^56".into()));
        }
        *last_seq = (*last_seq).max(s);
    }
    if let Some(p) = edit.prev_log_number {
        *prev_log = (*prev_log).max(p);
    }

    apply_cf_lifecycle(cfs, edit)?;
    apply_cf_files_and_logs(cfs, edit)
}

fn apply_cf_lifecycle(cfs: &mut BTreeMap<u32, ColumnFamilyMeta>, edit: &VersionEdit) -> Result<()> {
    for cf_edit in &edit.created_cfs {
        if cf_edit.max_levels < 2 {
            return Err(Error::InvalidArgument("CF max_levels must be >= 2".into()));
        }
        cfs.insert(
            cf_edit.cf_id,
            ColumnFamilyMeta {
                id: cf_edit.cf_id,
                name: cf_edit.name.clone(),
                max_levels: cf_edit.max_levels,
                log_number: 0,
                flushed_seq: 0,
                dropped: false,
                version: Arc::new(Version::new(cf_edit.max_levels)),
            },
        );
    }
    for &cf_id in &edit.dropped_cfs {
        if cf_id == DEFAULT_CF_ID {
            return Err(Error::InvalidArgument(
                "cannot drop default column family".into(),
            ));
        }
        let cf = cfs
            .get_mut(&cf_id)
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        cf.dropped = true;
    }
    Ok(())
}

fn apply_cf_files_and_logs(
    cfs: &mut BTreeMap<u32, ColumnFamilyMeta>,
    edit: &VersionEdit,
) -> Result<()> {
    for &(cf_id, log_num) in &edit.cf_log_numbers {
        let cf = cfs
            .get_mut(&cf_id)
            .filter(|c| !c.dropped)
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        cf.log_number = cf.log_number.max(log_num);
    }
    for &(cf_id, flushed_seq) in &edit.cf_flushed_seqs {
        if flushed_seq >= SEQUENCE_LIMIT {
            return Err(Error::InvalidState("cf_flushed_seq overflows 2^56".into()));
        }
        let cf = cfs
            .get_mut(&cf_id)
            .filter(|c| !c.dropped)
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        cf.flushed_seq = cf.flushed_seq.max(flushed_seq);
    }

    let mut per_cf_adds: BTreeMap<u32, Vec<(usize, Arc<_>)>> = BTreeMap::new();
    let mut per_cf_dels: BTreeMap<u32, Vec<(usize, u64)>> = BTreeMap::new();
    for (cf_id, level, meta) in &edit.added_files {
        per_cf_adds
            .entry(*cf_id)
            .or_default()
            .push((*level, Arc::clone(meta)));
    }
    for &(cf_id, level, file_num) in &edit.deleted_files {
        per_cf_dels
            .entry(cf_id)
            .or_default()
            .push((level, file_num));
    }

    let touched_cfs: HashSet<u32> = per_cf_adds
        .keys()
        .chain(per_cf_dels.keys())
        .copied()
        .collect();
    for cf_id in touched_cfs {
        let cf = cfs
            .get_mut(&cf_id)
            .filter(|c| !c.dropped)
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let adds = per_cf_adds.remove(&cf_id).unwrap_or_default();
        let dels = per_cf_dels.remove(&cf_id).unwrap_or_default();
        cf.version = Arc::new(cf.version.apply_edits(&adds, &dels)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{FaultFs, FaultRule, PosixFs, ValueType, encode_internal_key};
    use crate::manifest::version::FileMetaData;
    use bytes::Bytes;

    fn file_meta(num: u64, seqno: u64) -> Arc<FileMetaData> {
        Arc::new(FileMetaData {
            file_number: num,
            file_size: 2048,
            smallest_key: Bytes::from(encode_internal_key(b"a", 1, ValueType::Put)),
            largest_key: Bytes::from(encode_internal_key(b"z", 2, ValueType::Put)),
            num_entries: 10,
            num_deletions: 0,
            num_range_deletions: 0,
            num_merge_operands: 0,
            creation_time_secs: 0,
            global_seqno: seqno,
            has_range_tombstones: false,
        })
    }

    #[test]
    fn create_batch_apply_and_recover_multi_cf() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let mut vs =
            VersionSet::create_new(fs.clone(), dir.path(), ManifestConfig::default()).unwrap();

        let cf1 = vs.alloc_cf_id();
        let sst1 = vs.alloc_file_number();
        let sst2 = vs.alloc_file_number();
        vs.log_and_apply_batch(&[
            VersionEdit {
                created_cfs: vec![CreateColumnFamilyEdit {
                    cf_id: cf1,
                    name: "hot".into(),
                    max_levels: 7,
                }],
                cf_log_numbers: vec![(0, 10), (cf1, 15)],
                cf_flushed_seqs: vec![(0, 45)],
                last_sequence: Some(50),
                ..Default::default()
            },
            VersionEdit {
                added_files: vec![(0, 0, file_meta(sst1, 0)), (cf1, 1, file_meta(sst2, 42))],
                ..Default::default()
            },
        ])
        .unwrap();

        assert_eq!(vs.min_log_number(), 10);
        assert_eq!(vs.coldest_cf_for_wal(), Some((0, 10)));
        assert_eq!(vs.live_file_numbers(), HashSet::from([sst1, sst2]));

        // 禁止删除 default CF
        assert!(matches!(
            vs.log_and_apply(VersionEdit {
                dropped_cfs: vec![DEFAULT_CF_ID],
                ..Default::default()
            }),
            Err(Error::InvalidArgument(_))
        ));
        drop(vs);

        let mut recovered = VersionSet::recover(fs, dir.path(), ManifestConfig::default()).unwrap();
        assert_eq!(recovered.last_sequence(), 50);
        assert_eq!(recovered.min_log_number(), 10);
        assert_eq!(recovered.cf_meta(0).unwrap().flushed_seq, 45);
        assert_eq!(recovered.live_column_families().len(), 2);
        assert_eq!(
            recovered.current_version(cf1).unwrap().level(1)[0].global_seqno,
            42
        );

        recovered.advance_next_file_number(500);
        assert_eq!(recovered.alloc_file_number(), 500);
        recovered.rotate_manifest().unwrap();
        assert_eq!(recovered.cf_meta(0).unwrap().flushed_seq, 45);
    }

    #[test]
    fn rotation_and_fault_fs_resilience() {
        let dir = tempfile::tempdir().unwrap();
        let fault = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
        let cfg = ManifestConfig {
            max_manifest_size: 200,
            default_max_levels: 4,
            ..ManifestConfig::default()
        };
        let mut vs = VersionSet::create_new(fault.clone(), dir.path(), cfg).unwrap();

        // FailOnSync 时不得污染内存态
        fault.set_rules(vec![FaultRule::FailOnSync {
            path_prefix: dir.path().to_path_buf(),
        }]);
        let sst_bad = vs.alloc_file_number();
        assert!(
            vs.log_and_apply(VersionEdit {
                added_files: vec![(0, 0, file_meta(sst_bad, 0))],
                last_sequence: Some(999),
                ..Default::default()
            })
            .is_err()
        );
        assert_eq!(vs.last_sequence(), 0);
        assert!(!vs.current_version(0).unwrap().contains_file(sst_bad));
        fault.clear_rules();

        // 触发自动快照轮转并清理旧 MANIFEST
        for i in 0..4 {
            let f = vs.alloc_file_number();
            vs.log_and_apply(VersionEdit {
                added_files: vec![(0, 0, file_meta(f, 0))],
                last_sequence: Some(i + 1),
                ..Default::default()
            })
            .unwrap();
        }
        assert!(vs.manifest_file_number() > 1);
        assert!(!fault.exists(&manifest_path(dir.path(), 1)));

        // FailOnRename 失败时旧 CURRENT 仍可恢复
        fault.set_rules(vec![FaultRule::FailOnRename {
            path_prefix: dir.path().to_path_buf(),
        }]);
        assert!(vs.rotate_manifest().is_err());
        fault.clear_rules();
        drop(vs);

        let rec = VersionSet::recover(fault.clone(), dir.path(), cfg).unwrap();
        assert_eq!(rec.last_sequence(), 4);

        // 末尾 torn edit (不足 7B 半截头部) 自动截断自愈
        let cur_manifest = manifest_path(dir.path(), rec.manifest_file_number());
        drop(rec);
        let mut wf = fault.open_append(&cur_manifest).unwrap();
        wf.write_all(&[0xAB; 4]).unwrap();
        drop(wf);
        let healed = VersionSet::recover(fault.clone(), dir.path(), cfg).unwrap();
        assert_eq!(healed.last_sequence(), 4);
        drop(healed);

        // 缺失 CURRENT 硬报错 Corruption
        fault.remove_file(&current_path(dir.path())).unwrap();
        assert!(matches!(
            VersionSet::recover(fault, dir.path(), cfg),
            Err(Error::Corruption(_))
        ));
    }
}
