//! `SSTableReader` 打开阶段的文件句柄, 高优元数据块缓存与 MetaBlock 解码辅助.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;

use crate::cache::{BlockCache, BlockPriority, CacheKey, PinGuard, TableCacheKey};
use crate::common::{
    FileSystem, FragmentedRangeTombstones, InternalIterator, RandomAccessFile, Result,
};
use crate::sstable::block::Block;
use crate::sstable::filter::{BlockedBloom2FilterPolicy, BlockedBloomFilterPolicy, FilterPolicy};
use crate::sstable::format::{BlockHandle, read_block};
use crate::sstable::properties::{
    FILTER_BLOCK_PREFIX, PREFIX_FILTER_BLOCK_PREFIX, PROPERTIES_BLOCK_NAME, RANGE_DEL_BLOCK_NAME,
    SstProperties, decode_range_dels,
};
use crate::sstable::reader::SSTableOpenOptions;

pub(crate) fn open_sst_file(
    fs: &dyn FileSystem,
    path: &Path,
    opts: &SSTableOpenOptions,
) -> Result<Arc<dyn RandomAccessFile>> {
    if let Some(table_cache) = &opts.table_cache {
        let key = TableCacheKey {
            namespace_id: opts.table_cache_namespace,
            file_number: opts.file_number,
        };
        table_cache.get_or_open(key, fs, path)
    } else {
        fs.open_random_access(path)
    }
}

pub(crate) fn load_high_pri_block(
    file: &dyn RandomAccessFile,
    handle: BlockHandle,
    verify_checksums: bool,
    block_cache: Option<&Arc<BlockCache>>,
    namespace_id: u64,
    file_number: u64,
) -> Result<(Bytes, Option<PinGuard>)> {
    let key = CacheKey {
        namespace_id,
        file_number,
        block_offset: handle.offset,
    };
    if let Some(cache) = block_cache
        && let Some(guard) = cache.get_pinned(&key, BlockPriority::High)
    {
        return Ok((guard.as_bytes().clone(), Some(guard)));
    }
    let bytes = read_block(file, handle, verify_checksums)?;
    if let Some(cache) = block_cache {
        let guard = cache.insert_pinned(key, bytes.clone(), BlockPriority::High);
        return Ok((bytes, Some(guard)));
    }
    Ok((bytes, None))
}

#[allow(clippy::type_complexity)]
pub(crate) fn load_meta_blocks(
    file: &dyn RandomAccessFile,
    metaindex: &Block,
    opts: &SSTableOpenOptions,
) -> Result<(
    SstProperties,
    FragmentedRangeTombstones,
    Option<Bytes>,
    Option<PinGuard>,
    Option<Bytes>,
    Option<PinGuard>,
    Option<Arc<dyn FilterPolicy>>,
)> {
    let mut properties = SstProperties::default();
    if let Some(handle) = lookup_meta_handle(metaindex, PROPERTIES_BLOCK_NAME.as_bytes())? {
        let bytes = read_block(file, handle, opts.verify_checksums)?;
        properties = SstProperties::decode(&bytes)?;
    }

    let mut range_tombstones = FragmentedRangeTombstones::default();
    if let Some(handle) = lookup_meta_handle(metaindex, RANGE_DEL_BLOCK_NAME.as_bytes())? {
        let bytes = read_block(file, handle, opts.verify_checksums)?;
        let mut raw_rt = decode_range_dels(&bytes)?;
        if let Some(gseq) = opts.global_seqno.filter(|&g| g != 0) {
            for rt in &mut raw_rt {
                if rt.sequence == 0 {
                    rt.sequence = gseq;
                }
            }
        }
        range_tombstones = FragmentedRangeTombstones::from_tombstones(raw_rt);
    }

    let effective_policy: Option<Arc<dyn FilterPolicy>> =
        match (&opts.filter_policy, properties.filter_policy_name.as_str()) {
            (None, _) => None,
            (Some(p), name) if name.is_empty() || name == p.name() => Some(Arc::clone(p)),
            (Some(_), "aidb.BlockedBloom") => Some(Arc::new(BlockedBloomFilterPolicy::default())),
            (Some(_), "aidb.BlockedBloom2") => Some(Arc::new(BlockedBloom2FilterPolicy::default())),
            (Some(p), _) => Some(Arc::clone(p)),
        };

    let mut filter_data = None;
    let mut filter_pin = None;
    let mut prefix_filter_data = None;
    let mut prefix_filter_pin = None;
    if let Some(policy) = &effective_policy {
        let filter_key = format!("{FILTER_BLOCK_PREFIX}{}", policy.name());
        if let Some(handle) = lookup_meta_handle(metaindex, filter_key.as_bytes())? {
            let (bytes, pin) = load_high_pri_block(
                file,
                handle,
                opts.verify_checksums,
                opts.block_cache.as_ref(),
                opts.block_cache_namespace,
                opts.file_number,
            )?;
            filter_data = Some(bytes);
            filter_pin = pin;
        }
        let pf_key = format!("{PREFIX_FILTER_BLOCK_PREFIX}{}", policy.name());
        if let Some(handle) = lookup_meta_handle(metaindex, pf_key.as_bytes())? {
            let (bytes, pin) = load_high_pri_block(
                file,
                handle,
                opts.verify_checksums,
                opts.block_cache.as_ref(),
                opts.block_cache_namespace,
                opts.file_number,
            )?;
            prefix_filter_data = Some(bytes);
            prefix_filter_pin = pin;
        }
    }

    Ok((
        properties,
        range_tombstones,
        filter_data,
        filter_pin,
        prefix_filter_data,
        prefix_filter_pin,
        effective_policy,
    ))
}

pub(crate) fn lookup_meta_handle(metaindex: &Block, name: &[u8]) -> Result<Option<BlockHandle>> {
    let mut iter = metaindex.iter(false, None);
    iter.seek(name);
    iter.status()?;
    if iter.valid() && iter.key().cmp(name) == Ordering::Equal {
        let (handle, _) = BlockHandle::decode_from(iter.value())?;
        return Ok(Some(handle));
    }
    Ok(None)
}
