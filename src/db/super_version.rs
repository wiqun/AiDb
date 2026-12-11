//! `SuperVersion` 无锁读视图, `ColumnFamilyData` 与多层 `MergeOperator` 点查引擎.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use arc_swap::ArcSwap;
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};

use crate::cache::{BlockCache, TableCache};
use crate::common::{
    ColumnFamilyOptions, CompactionPointReader, Error, FileSystem, MergeOperator, MergeOutput,
    PointLookup, ReadOptions, Result, SequenceNumber, Statistics,
};
use crate::compaction::CompactionPicker;
use crate::db::inner::DbInner;
use crate::manifest::{FileMetaData, Version};
use crate::memtable::{ImmutableMemTable, MemTable};
use crate::sstable::{
    BlockedBloom2FilterPolicy, FilterPolicy, SSTableOpenOptions, SstReaderCache, SstTableOpener,
};

/// 单个 `ColumnFamily` 在某一逻辑时刻的无锁只读视图.
pub struct SuperVersion {
    #[allow(dead_code)]
    pub sv_number: u64,
    #[allow(dead_code)]
    pub cf_id: u32,
    pub active_mem: Arc<MemTable>,
    pub imm_mems: Vec<Arc<ImmutableMemTable>>,
    pub version: Arc<Version>,
    pub cf_options: ColumnFamilyOptions,
    pub pending_compaction_bytes: u64,
}

impl SuperVersion {
    /// 收集本视图正在引用的全部 SST 文件编号 (用于延迟物理清理).
    pub fn collect_referenced_files(&self, out: &mut HashSet<u64>) {
        for lvl in 0..self.version.max_levels() {
            for f in self.version.level(lvl) {
                out.insert(f.file_number);
            }
        }
    }
}

/// 受列族互斥锁保护的可变状态 (仅写路径切分, Flush 与 Compaction 安装更新).
pub struct CfMutableState {
    pub active_mem: Arc<MemTable>,
    pub imm_mems: Vec<Arc<ImmutableMemTable>>,
    pub version: Arc<Version>,
    pub next_sv_number: u64,
    pub next_mem_id: u64,
    pub flushing_mem_id: Option<u64>,
    pub last_flushed_mem_id: u64,
}

/// 单个 `ColumnFamily` 的运行时隔离控制块.
pub struct ColumnFamilyData {
    pub id: u32,
    pub name: String,
    pub options: ColumnFamilyOptions,
    pub dropped: AtomicBool,
    pub super_version: ArcSwap<SuperVersion>,
    pub live_svs: Mutex<Vec<Weak<SuperVersion>>>,
    pub state: Mutex<CfMutableState>,
    pub flush_cv: Condvar,
}

impl ColumnFamilyData {
    pub fn new(
        id: u32,
        name: String,
        options: ColumnFamilyOptions,
        version: Arc<Version>,
        initial_log_number: u64,
        dropped: bool,
    ) -> Self {
        let active_mem = Arc::new(MemTable::new(1, initial_log_number));
        let pending_compaction_bytes =
            CompactionPicker::estimate_pending_compaction_bytes(&version, &options);
        let sv = Arc::new(SuperVersion {
            sv_number: 1,
            cf_id: id,
            active_mem: Arc::clone(&active_mem),
            imm_mems: Vec::new(),
            version: Arc::clone(&version),
            cf_options: options.clone(),
            pending_compaction_bytes,
        });
        let initial_weak = Arc::downgrade(&sv);
        Self {
            id,
            name,
            options,
            dropped: AtomicBool::new(dropped),
            super_version: ArcSwap::from(sv),
            live_svs: Mutex::new(vec![initial_weak]),
            state: Mutex::new(CfMutableState {
                active_mem,
                imm_mems: Vec::new(),
                version,
                next_sv_number: 2,
                next_mem_id: 2,
                flushing_mem_id: None,
                last_flushed_mem_id: 0,
            }),
            flush_cv: Condvar::new(),
        }
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    pub fn load_super_version(&self) -> Arc<SuperVersion> {
        self.super_version.load_full()
    }

    /// 基于锁内最新 `CfMutableState` 原子发布新 `SuperVersion`.
    pub fn install_super_version_locked(&self, st: &mut CfMutableState) -> Arc<SuperVersion> {
        let sv_num = st.next_sv_number;
        st.next_sv_number += 1;
        let pending_compaction_bytes =
            CompactionPicker::estimate_pending_compaction_bytes(&st.version, &self.options);
        let sv = Arc::new(SuperVersion {
            sv_number: sv_num,
            cf_id: self.id,
            active_mem: Arc::clone(&st.active_mem),
            imm_mems: st.imm_mems.clone(),
            version: Arc::clone(&st.version),
            cf_options: self.options.clone(),
            pending_compaction_bytes,
        });
        {
            let mut live = self.live_svs.lock();
            live.retain(|w| w.strong_count() > 0);
            live.push(Arc::downgrade(&sv));
        }
        self.super_version.store(Arc::clone(&sv));
        sv
    }

    /// 收集本列族全部存活历史/当前 `SuperVersion` 引用的 SST 文件编号, 并顺手清理死引用.
    pub fn collect_all_referenced_files(&self, out: &mut HashSet<u64>) {
        let mut live = self.live_svs.lock();
        live.retain(|w| {
            if let Some(sv) = w.upgrade() {
                sv.collect_referenced_files(out);
                true
            } else {
                false
            }
        });
        drop(live);
        self.super_version.load().collect_referenced_files(out);
    }
}

/// 构建打开 SST 使用的基础配置.
pub struct SstReadEnv<'a> {
    pub db_dir: &'a Path,
    pub fs: &'a Arc<dyn FileSystem>,
    pub block_cache: Option<&'a Arc<BlockCache>>,
    pub block_cache_namespace: u64,
    pub table_cache: Option<&'a Arc<TableCache>>,
    pub table_cache_namespace: u64,
    pub reader_cache: &'a Arc<SstReaderCache>,
    pub statistics: Option<&'a Arc<Statistics>>,
}

impl<'a> SstReadEnv<'a> {
    pub fn base_open_options(&self, cf_options: &ColumnFamilyOptions) -> SSTableOpenOptions {
        let filter_policy: Option<Arc<dyn FilterPolicy>> =
            if cf_options.bloom_false_positive_rate > 0.0 {
                Some(Arc::new(BlockedBloom2FilterPolicy::default()))
            } else {
                None
            };
        SSTableOpenOptions {
            file_number: 0,
            block_cache: self.block_cache.cloned(),
            block_cache_namespace: self.block_cache_namespace,
            table_cache: self.table_cache.cloned(),
            table_cache_namespace: self.table_cache_namespace,
            filter_policy,
            verify_checksums: true,
            global_seqno: None,
            statistics: self.statistics.cloned(),
        }
    }

    pub fn opener(&self, cf_options: &ColumnFamilyOptions) -> SstTableOpener {
        SstTableOpener::new(
            self.db_dir.to_path_buf(),
            Arc::clone(self.fs),
            self.base_open_options(cf_options),
        )
        .with_reader_cache(Arc::clone(self.reader_cache))
    }

    /// 命中 `SstReaderCache` 时零 `PathBuf`/`FilterPolicy` 堆分配地借用 `&SSTableReader`.
    pub fn with_sst_reader<R, F>(
        &self,
        file_number: u64,
        global_seqno: SequenceNumber,
        cf_options: &ColumnFamilyOptions,
        use_reader: F,
    ) -> Result<R>
    where
        F: FnOnce(&crate::sstable::SSTableReader) -> Result<R>,
    {
        self.reader_cache.get_or_open_with(
            file_number,
            || {
                let path = crate::sstable::sst_path(self.db_dir, file_number);
                let opts = self
                    .base_open_options(cf_options)
                    .with_file(file_number, global_seqno);
                crate::sstable::SSTableReader::open(self.fs.as_ref(), &path, opts)
            },
            use_reader,
        )
    }
}

enum StepOutcome {
    Value(Option<Bytes>),
    Continue,
}

/// 在给定 `SuperVersion` 与 `read_seq` 上执行无锁多层点查与 `MergeOperator` 折叠.
pub fn lookup_in_super_version(
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    read_opts: &ReadOptions,
    user_key: &[u8],
    read_seq: SequenceNumber,
) -> Result<Option<Bytes>> {
    let mut operands_newest_first: Vec<Bytes> = Vec::new();
    let merge_op = sv.cf_options.merge_operator.as_deref();

    if !sv.active_mem.is_empty()
        && let StepOutcome::Value(res) = apply_point_lookup(
            sv.active_mem.get(user_key, read_seq),
            user_key,
            merge_op,
            &mut operands_newest_first,
        )?
    {
        return Ok(res);
    }

    for imm in &sv.imm_mems {
        if let StepOutcome::Value(res) = apply_point_lookup(
            imm.get(user_key, read_seq),
            user_key,
            merge_op,
            &mut operands_newest_first,
        )? {
            return Ok(res);
        }
    }

    for f in sv.version.level(0) {
        if user_key < f.smallest_user_key() || user_key > f.largest_user_key() {
            continue;
        }
        if let StepOutcome::Value(res) = lookup_single_sst(
            f,
            sv,
            env,
            read_opts,
            user_key,
            read_seq,
            merge_op,
            &mut operands_newest_first,
        )? {
            return Ok(res);
        }
    }

    for lvl in 1..sv.version.max_levels() {
        let files = sv.version.level(lvl);
        if files.is_empty() {
            continue;
        }
        let mut idx = files.partition_point(|f| f.largest_user_key() < user_key);
        while idx < files.len() && files[idx].smallest_user_key() <= user_key {
            if let StepOutcome::Value(res) = lookup_single_sst(
                &files[idx],
                sv,
                env,
                read_opts,
                user_key,
                read_seq,
                merge_op,
                &mut operands_newest_first,
            )? {
                return Ok(res);
            }
            idx += 1;
        }
    }

    if operands_newest_first.is_empty() {
        Ok(None)
    } else {
        fold_merge_operands(user_key, None, merge_op, &mut operands_newest_first)
    }
}

fn apply_point_lookup(
    lookup: PointLookup,
    user_key: &[u8],
    merge_op: Option<&dyn MergeOperator>,
    operands_newest_first: &mut Vec<Bytes>,
) -> Result<StepOutcome> {
    match lookup {
        PointLookup::NotFound => Ok(StepOutcome::Continue),
        PointLookup::Found(v) => {
            if operands_newest_first.is_empty() {
                Ok(StepOutcome::Value(Some(v)))
            } else {
                Ok(StepOutcome::Value(fold_merge_operands(
                    user_key,
                    Some(&v),
                    merge_op,
                    operands_newest_first,
                )?))
            }
        }
        PointLookup::Deleted => {
            if operands_newest_first.is_empty() {
                Ok(StepOutcome::Value(None))
            } else {
                Ok(StepOutcome::Value(fold_merge_operands(
                    user_key,
                    None,
                    merge_op,
                    operands_newest_first,
                )?))
            }
        }
        PointLookup::MergeWithBase { base, operands } => {
            operands_newest_first.extend(operands.into_iter().rev());
            Ok(StepOutcome::Value(fold_merge_operands(
                user_key,
                Some(&base),
                merge_op,
                operands_newest_first,
            )?))
        }
        PointLookup::MergeWithDeletion { operands } => {
            operands_newest_first.extend(operands.into_iter().rev());
            Ok(StepOutcome::Value(fold_merge_operands(
                user_key,
                None,
                merge_op,
                operands_newest_first,
            )?))
        }
        PointLookup::MergePartial { operands } => {
            operands_newest_first.extend(operands.into_iter().rev());
            Ok(StepOutcome::Continue)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn lookup_single_sst(
    meta: &FileMetaData,
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    read_opts: &ReadOptions,
    user_key: &[u8],
    read_seq: SequenceNumber,
    merge_op: Option<&dyn MergeOperator>,
    operands_newest_first: &mut Vec<Bytes>,
) -> Result<StepOutcome> {
    let lookup = env.with_sst_reader(
        meta.file_number,
        meta.global_seqno,
        &sv.cf_options,
        |reader| reader.get(read_opts, user_key, read_seq),
    )?;
    apply_point_lookup(lookup, user_key, merge_op, operands_newest_first)
}

fn fold_merge_operands(
    user_key: &[u8],
    base: Option<&[u8]>,
    merge_op: Option<&dyn MergeOperator>,
    operands_newest_first: &mut [Bytes],
) -> Result<Option<Bytes>> {
    let Some(op) = merge_op else {
        return Ok(base.map(Bytes::copy_from_slice));
    };
    operands_newest_first.reverse();
    let refs: Vec<&[u8]> = operands_newest_first.iter().map(Bytes::as_ref).collect();
    match op.full_merge(user_key, base, &refs)? {
        MergeOutput::Put(v) => Ok(Some(Bytes::from(v))),
        MergeOutput::Delete => Ok(None),
    }
}

/// 供 `CompactionFilter::filter_with_reader` 使用的只读点查句柄 (不计入前台统计).
pub(crate) struct DbCompactionPointReader {
    db: Arc<DbInner>,
    cf: Arc<ColumnFamilyData>,
}

impl DbCompactionPointReader {
    pub(crate) fn new(db: Arc<DbInner>, cf: Arc<ColumnFamilyData>) -> Self {
        Self { db, cf }
    }

    fn read_from_cf(&self, cf: &ColumnFamilyData, user_key: &[u8]) -> Result<Option<Vec<u8>>> {
        let sv = cf.super_version.load();
        let seq = self.db.committed_seq.load(Ordering::Acquire);
        let mut env = self.db.sst_env();
        env.statistics = None;
        let res = lookup_in_super_version(&sv, &env, &ReadOptions::default(), user_key, seq)?;
        Ok(res.map(|b| b.to_vec()))
    }
}

impl CompactionPointReader for DbCompactionPointReader {
    fn get(&self, user_key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read_from_cf(&self.cf, user_key)
    }

    fn get_cf(&self, cf_id: u32, user_key: &[u8]) -> Result<Option<Vec<u8>>> {
        if cf_id == self.cf.id {
            if self.cf.is_dropped() {
                return Err(Error::ColumnFamilyDropped(cf_id));
            }
            return self.read_from_cf(&self.cf, user_key);
        }
        let target = self.db.cf_registry.get_live(cf_id)?;
        self.read_from_cf(&target, user_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ConcatMerge;

    impl MergeOperator for ConcatMerge {
        fn name(&self) -> &str {
            "concat"
        }

        fn full_merge(
            &self,
            _key: &[u8],
            existing: Option<&[u8]>,
            operands: &[&[u8]],
        ) -> Result<MergeOutput> {
            let mut out = existing.map(<[u8]>::to_vec).unwrap_or_default();
            for op in operands {
                out.extend_from_slice(op);
            }
            Ok(MergeOutput::Put(out))
        }
    }

    #[test]
    fn apply_point_lookup_folds_partial_operands_across_layers() {
        let merge_op = ConcatMerge;
        let mut ops = Vec::new();
        assert!(matches!(
            apply_point_lookup(
                PointLookup::MergePartial {
                    operands: vec![Bytes::from_static(b"2"), Bytes::from_static(b"3")],
                },
                b"k",
                Some(&merge_op),
                &mut ops,
            )
            .unwrap(),
            StepOutcome::Continue
        ));
        let outcome = apply_point_lookup(
            PointLookup::Found(Bytes::from_static(b"1")),
            b"k",
            Some(&merge_op),
            &mut ops,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            StepOutcome::Value(Some(v)) if v == Bytes::from_static(b"123")
        ));
    }
}
