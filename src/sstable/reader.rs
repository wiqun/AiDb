//! `SSTableReader` 并发安全点查, 元数据常驻缓存与 `global_seqno` 透明映射.

use std::cmp::Ordering;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use bytes::Bytes;

use crate::cache::{BlockCache, BlockPriority, CacheKey, PinGuard, TableCache, TableCacheKey};
use crate::common::{
    Error, FileSystem, FragmentedRangeTombstones, InternalIterator, RandomAccessFile, ReadOptions,
    Result, SequenceNumber, Statistics, ValueType, encode_internal_key_buffered, extract_sequence,
    extract_user_key, extract_value_type,
};
use crate::sstable::block::Block;
use crate::sstable::filter::{BlockedBloom2FilterPolicy, BlockedBloomFilterPolicy, FilterPolicy};
use crate::sstable::format::{
    BlockHandle, FOOTER_ENCODED_LENGTH, Footer, decode_raw_block, read_block,
};
use crate::sstable::iterator::SSTableIterator;
use crate::sstable::properties::{
    FILTER_BLOCK_PREFIX, PREFIX_FILTER_BLOCK_PREFIX, PROPERTIES_BLOCK_NAME, RANGE_DEL_BLOCK_NAME,
    SstProperties, decode_range_dels,
};

/// 点查返回值, 与 `memtable::MemLookup` 保持同构语义.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SstLookup {
    Found(Bytes),
    Deleted,
    Merge(Bytes),
    NotFound,
}

/// `SSTableReader::open` 打开配置.
#[derive(Clone)]
pub struct SSTableOpenOptions {
    pub file_number: u64,
    pub block_cache: Option<Arc<BlockCache>>,
    pub block_cache_namespace: u64,
    pub table_cache: Option<Arc<TableCache>>,
    pub table_cache_namespace: u64,
    pub filter_policy: Option<Arc<dyn FilterPolicy>>,
    pub verify_checksums: bool,
    pub global_seqno: Option<SequenceNumber>,
    pub statistics: Option<Arc<Statistics>>,
}

impl Default for SSTableOpenOptions {
    fn default() -> Self {
        Self {
            file_number: 0,
            block_cache: None,
            block_cache_namespace: 0,
            table_cache: None,
            table_cache_namespace: 0,
            filter_policy: Some(Arc::new(BlockedBloom2FilterPolicy::default())),
            verify_checksums: true,
            global_seqno: None,
            statistics: None,
        }
    }
}

const INITIAL_READAHEAD_SIZE: usize = 8 * 1024;
const MAX_READAHEAD_SIZE: usize = 256 * 1024;
const READAHEAD_TRIGGER_COUNT: u8 = 2;

/// 顺序迭代自适应前向预读窗口.
pub(crate) struct SeqReadahead {
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
    expected_next_offset: u64,
    seq_misses: u8,
    readahead_size: usize,
}

impl SeqReadahead {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            buf_start: 0,
            buf_len: 0,
            expected_next_offset: u64::MAX,
            seq_misses: 0,
            readahead_size: INITIAL_READAHEAD_SIZE,
        }
    }

    #[inline]
    pub(crate) fn on_non_sequential(&mut self) {
        self.seq_misses = 0;
        self.readahead_size = INITIAL_READAHEAD_SIZE;
    }

    fn try_slice(&self, offset: u64, total_len: usize) -> Option<&[u8]> {
        if self.buf_len == 0 || offset < self.buf_start {
            return None;
        }
        let rel = usize::try_from(offset - self.buf_start).ok()?;
        let end = rel.checked_add(total_len)?;
        (end <= self.buf_len).then(|| &self.buf[rel..end])
    }
}

/// 只读 SSTable 文件视图 (支持多线程并发点查与迭代).
pub struct SSTableReader {
    file: Arc<dyn RandomAccessFile>,
    file_number: u64,
    file_size: u64,
    block_cache: Option<Arc<BlockCache>>,
    block_cache_namespace: u64,
    index_block: Block,
    _index_pin: Option<PinGuard>,
    filter_data: Option<Bytes>,
    _filter_pin: Option<PinGuard>,
    prefix_filter_data: Option<Bytes>,
    _prefix_filter_pin: Option<PinGuard>,
    filter_policy: Option<Arc<dyn FilterPolicy>>,
    range_tombstones: FragmentedRangeTombstones,
    properties: SstProperties,
    global_seqno: Option<SequenceNumber>,
    statistics: Option<Arc<Statistics>>,
}

impl SSTableReader {
    /// 打开并校验 SSTable 文件, 加载 `Footer`, `IndexBlock`, `Filter`, `RangeDel` 与 `SstProperties`.
    pub fn open(fs: &dyn FileSystem, path: &Path, opts: SSTableOpenOptions) -> Result<Arc<Self>> {
        let file = open_sst_file(fs, path, &opts)?;
        let file_size = file.len()?;
        if file_size < FOOTER_ENCODED_LENGTH as u64 {
            return Err(Error::Corruption(format!(
                "SSTable file too small ({file_size}B)"
            )));
        }

        let mut footer_buf = [0u8; FOOTER_ENCODED_LENGTH];
        file.read_exact_at(file_size - FOOTER_ENCODED_LENGTH as u64, &mut footer_buf)?;
        let footer = Footer::decode(&footer_buf)?;

        let (index_bytes, index_pin) = load_high_pri_block(
            file.as_ref(),
            footer.index_handle,
            opts.verify_checksums,
            opts.block_cache.as_ref(),
            opts.block_cache_namespace,
            opts.file_number,
        )?;
        let index_block = Block::from_bytes(index_bytes)?;

        let metaindex_bytes = read_block(
            file.as_ref(),
            footer.metaindex_handle,
            opts.verify_checksums,
        )?;
        let metaindex_block = Block::from_bytes(metaindex_bytes)?;

        let (
            properties,
            range_tombstones,
            filter_data,
            filter_pin,
            prefix_filter_data,
            prefix_filter_pin,
            effective_policy,
        ) = load_meta_blocks(file.as_ref(), &metaindex_block, &opts)?;

        Ok(Arc::new(Self {
            file,
            file_number: opts.file_number,
            file_size,
            block_cache: opts.block_cache,
            block_cache_namespace: opts.block_cache_namespace,
            index_block,
            _index_pin: index_pin,
            filter_data,
            _filter_pin: filter_pin,
            prefix_filter_data,
            _prefix_filter_pin: prefix_filter_pin,
            filter_policy: effective_policy,
            range_tombstones,
            properties,
            global_seqno: opts.global_seqno,
            statistics: opts.statistics,
        }))
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn properties(&self) -> &SstProperties {
        &self.properties
    }

    pub fn range_tombstones(&self) -> &FragmentedRangeTombstones {
        &self.range_tombstones
    }

    pub(crate) fn index_block(&self) -> &Block {
        &self.index_block
    }

    pub(crate) fn global_seqno(&self) -> Option<SequenceNumber> {
        self.global_seqno
    }

    /// 检查给定前缀是否可能存在于本 `SSTable` 中 (`false` 表示必不存在).
    pub fn prefix_may_match(&self, prefix: &[u8]) -> bool {
        if let (Some(policy), Some(filter)) = (&self.filter_policy, &self.prefix_filter_data) {
            policy.key_may_match(prefix, filter)
        } else {
            true
        }
    }

    /// 读取并解析指定的 `DataBlock` (优先复用 `BlockCache` 已解析 `Arc<Block>` 视图).
    pub(crate) fn read_data_block(
        &self,
        handle: BlockHandle,
        read_opts: &ReadOptions,
    ) -> Result<Arc<Block>> {
        let key = CacheKey {
            namespace_id: self.block_cache_namespace,
            file_number: self.file_number,
            block_offset: handle.offset,
        };
        if let Some(cache) = &self.block_cache {
            match cache.get_parsed::<Block>(&key, BlockPriority::Data) {
                Ok(block) => return Ok(block),
                Err(Some(raw)) => return Ok(Arc::new(Block::from_bytes(raw)?)),
                Err(None) => {}
            }
        }

        let raw = read_block(self.file.as_ref(), handle, read_opts.verify_checksums)?;
        let block = Arc::new(Block::from_bytes(raw.clone())?);
        if read_opts.fill_cache
            && let Some(cache) = &self.block_cache
        {
            cache.insert_parsed(key, raw, Arc::clone(&block), BlockPriority::Data);
        }
        Ok(block)
    }

    /// 带自适应顺序预读的 `DataBlock` 读取 (零影响点查热路径, 遇错回退精确单块读).
    pub(crate) fn read_data_block_with_readahead(
        &self,
        handle: BlockHandle,
        read_opts: &ReadOptions,
        ra: &mut SeqReadahead,
    ) -> Result<Arc<Block>> {
        let total_len = usize::try_from(handle.total_disk_size())
            .map_err(|_| Error::Corruption("block size exceeds usize".into()))?;
        let next_off = handle.offset.saturating_add(handle.total_disk_size());

        let key = CacheKey {
            namespace_id: self.block_cache_namespace,
            file_number: self.file_number,
            block_offset: handle.offset,
        };
        if let Some(cache) = &self.block_cache {
            match cache.get_parsed::<Block>(&key, BlockPriority::Data) {
                Ok(block) => {
                    ra.expected_next_offset = next_off;
                    return Ok(block);
                }
                Err(Some(raw)) => {
                    ra.expected_next_offset = next_off;
                    return Ok(Arc::new(Block::from_bytes(raw)?));
                }
                Err(None) => {}
            }
        }

        if let Some(slice) = ra.try_slice(handle.offset, total_len) {
            let raw = decode_raw_block(slice, handle.offset, read_opts.verify_checksums)?;
            let block = Arc::new(Block::from_bytes(raw.clone())?);
            if read_opts.fill_cache
                && let Some(cache) = &self.block_cache
            {
                cache.insert_parsed(key, raw, Arc::clone(&block), BlockPriority::Data);
            }
            ra.expected_next_offset = next_off;
            return Ok(block);
        }

        if handle.offset == ra.expected_next_offset {
            ra.seq_misses = ra.seq_misses.saturating_add(1);
        } else {
            ra.seq_misses = 0;
            ra.readahead_size = INITIAL_READAHEAD_SIZE;
        }
        ra.buf_len = 0;

        if ra.seq_misses >= READAHEAD_TRIGGER_COUNT {
            let avail =
                usize::try_from(self.file_size.saturating_sub(handle.offset)).unwrap_or(usize::MAX);
            let fetch_len = ra.readahead_size.max(total_len).min(avail);
            if fetch_len >= total_len {
                ra.buf.resize(fetch_len, 0);
                if self
                    .file
                    .read_exact_at(handle.offset, &mut ra.buf[..fetch_len])
                    .is_ok()
                {
                    ra.buf_start = handle.offset;
                    ra.buf_len = fetch_len;
                    ra.readahead_size = (ra.readahead_size * 2).min(MAX_READAHEAD_SIZE);
                    if let Some(slice) = ra.try_slice(handle.offset, total_len) {
                        let raw =
                            decode_raw_block(slice, handle.offset, read_opts.verify_checksums)?;
                        let block = Arc::new(Block::from_bytes(raw.clone())?);
                        if read_opts.fill_cache
                            && let Some(cache) = &self.block_cache
                        {
                            cache.insert_parsed(key, raw, Arc::clone(&block), BlockPriority::Data);
                        }
                        ra.expected_next_offset = next_off;
                        return Ok(block);
                    }
                } else {
                    ra.buf_len = 0;
                }
            }
        }

        let raw = read_block(self.file.as_ref(), handle, read_opts.verify_checksums)?;
        let block = Arc::new(Block::from_bytes(raw.clone())?);
        if read_opts.fill_cache
            && let Some(cache) = &self.block_cache
        {
            cache.insert_parsed(key, raw, Arc::clone(&block), BlockPriority::Data);
        }
        ra.expected_next_offset = next_off;
        Ok(block)
    }

    /// 创建 `'static` 生命周期的双向 `SSTableIterator`.
    pub fn iter(self: &Arc<Self>, read_opts: ReadOptions) -> SSTableIterator {
        SSTableIterator::new(Arc::clone(self), read_opts)
    }

    /// 点查指定 `user_key` 在 `read_seq` 下的最新可见状态.
    pub fn get(
        &self,
        read_opts: &ReadOptions,
        user_key: &[u8],
        read_seq: SequenceNumber,
    ) -> Result<SstLookup> {
        let range_del_seq = self.effective_range_del_seq(user_key, read_seq);

        if let (Some(policy), Some(filter)) = (&self.filter_policy, &self.filter_data)
            && !policy.key_may_match(user_key, filter)
        {
            if let Some(stats) = &self.statistics {
                stats.bloom_useful.fetch_add(1, AtomicOrdering::Relaxed);
            }
            return Ok(range_del_fallback(range_del_seq));
        }

        let Some(handle) = self.find_index_block_handle(user_key, read_seq)? else {
            return Ok(range_del_fallback(range_del_seq));
        };

        let data_block = self.read_data_block(handle, read_opts)?;
        if !data_block.hash_may_contain_user_key(user_key) {
            self.record_bloom_fp();
            return Ok(range_del_fallback(range_del_seq));
        }

        let mut lookup: Option<SstLookup> = None;
        encode_internal_key_buffered(user_key, read_seq, ValueType::Put, |target| {
            lookup = data_block.seek_internal_point(target, self.global_seqno, |k, v| {
                if extract_user_key(k) != user_key {
                    return Ok(range_del_fallback(range_del_seq));
                }
                let point_seq = extract_sequence(k)?;
                if range_del_seq.is_some_and(|rseq| point_seq < rseq) {
                    return Ok(SstLookup::Deleted);
                }
                match extract_value_type(k)? {
                    ValueType::Put => Ok(SstLookup::Found(v)),
                    ValueType::Delete | ValueType::RangeDelete => Ok(SstLookup::Deleted),
                    ValueType::Merge => Ok(SstLookup::Merge(v)),
                }
            })?;
            Ok::<_, Error>(())
        })?;

        if let Some(res) = lookup {
            if matches!(res, SstLookup::NotFound) {
                self.record_bloom_fp();
            }
            return Ok(res);
        }

        self.record_bloom_fp();
        Ok(range_del_fallback(range_del_seq))
    }

    fn effective_range_del_seq(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
    ) -> Option<SequenceNumber> {
        let raw_seq = self.range_tombstones.max_covering_seq(user_key, read_seq)?;
        if raw_seq == 0 {
            self.global_seqno.filter(|&g| g <= read_seq).or(Some(0))
        } else {
            Some(raw_seq)
        }
    }

    fn find_index_block_handle(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
    ) -> Result<Option<BlockHandle>> {
        let mut handle = None;
        encode_internal_key_buffered(user_key, read_seq, ValueType::Put, |target| {
            handle = self.index_block.seek_internal_point(target, None, |_, v| {
                let (h, _) = BlockHandle::decode_from(&v)?;
                Ok(h)
            })?;
            Ok::<_, Error>(())
        })?;
        Ok(handle)
    }

    fn record_bloom_fp(&self) {
        if self.filter_data.is_some()
            && let Some(stats) = &self.statistics
        {
            stats
                .bloom_false_positive
                .fetch_add(1, AtomicOrdering::Relaxed);
        }
    }
}

fn range_del_fallback(range_del_seq: Option<SequenceNumber>) -> SstLookup {
    if range_del_seq.is_some() {
        SstLookup::Deleted
    } else {
        SstLookup::NotFound
    }
}

fn open_sst_file(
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

fn load_high_pri_block(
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
fn load_meta_blocks(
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
        let raw_rt = decode_range_dels(&bytes)?;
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

fn lookup_meta_handle(metaindex: &Block, name: &[u8]) -> Result<Option<BlockHandle>> {
    let mut iter = metaindex.iter(false, None);
    iter.seek(name);
    iter.status()?;
    if iter.valid() && iter.key().cmp(name) == Ordering::Equal {
        let (handle, _) = BlockHandle::decode_from(iter.value())?;
        return Ok(Some(handle));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::cache::BlockCacheConfig;
    use crate::common::{FaultFs, FaultRule, PosixFs, RangeTombstone, encode_internal_key};
    use crate::sstable::builder::{SSTableBuilder, SSTableBuilderOptions};

    #[test]
    fn reader_get_snapshot_visibility_and_lookup_states() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("mvcc.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

        builder
            .add(&encode_internal_key(b"k", 40, ValueType::Put), b"v40")
            .expect("put 40");
        builder
            .add(&encode_internal_key(b"k", 30, ValueType::Merge), b"m30")
            .expect("merge 30");
        builder
            .add(&encode_internal_key(b"k", 20, ValueType::Delete), b"")
            .expect("del 20");
        builder
            .add(&encode_internal_key(b"k", 10, ValueType::Put), b"v10")
            .expect("put 10");
        builder.finish().expect("finish");

        let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
        let ro = ReadOptions::default();

        assert_eq!(reader.get(&ro, b"k", 5).expect("5"), SstLookup::NotFound);
        assert_eq!(
            reader.get(&ro, b"k", 10).expect("10"),
            SstLookup::Found(Bytes::from_static(b"v10"))
        );
        assert_eq!(reader.get(&ro, b"k", 20).expect("20"), SstLookup::Deleted);
        assert_eq!(
            reader.get(&ro, b"k", 30).expect("30"),
            SstLookup::Merge(Bytes::from_static(b"m30"))
        );
        assert_eq!(
            reader.get(&ro, b"k", 40).expect("40"),
            SstLookup::Found(Bytes::from_static(b"v40"))
        );
    }

    #[test]
    fn reader_get_respects_range_tombstone() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("rdel.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

        builder
            .add(&encode_internal_key(b"k", 30, ValueType::Put), b"v30")
            .expect("put 30");
        builder
            .add(&encode_internal_key(b"k", 10, ValueType::Put), b"v10")
            .expect("put 10");
        builder
            .add_range_tombstone(RangeTombstone {
                start: Bytes::from_static(b"a"),
                end: Bytes::from_static(b"z"),
                sequence: 20,
            })
            .expect("rt");
        builder.finish().expect("finish");

        let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
        let ro = ReadOptions::default();
        assert_eq!(
            reader.get(&ro, b"k", 15).expect("15"),
            SstLookup::Found(Bytes::from_static(b"v10"))
        );
        assert_eq!(reader.get(&ro, b"k", 25).expect("25"), SstLookup::Deleted);
        assert_eq!(
            reader.get(&ro, b"k", 35).expect("35"),
            SstLookup::Found(Bytes::from_static(b"v30"))
        );
    }

    #[test]
    fn reader_bloom_filter_skips_missing_keys() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("bloom.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        for i in 0..500u32 {
            let k = encode_internal_key(format!("present-{i:04}").as_bytes(), 1, ValueType::Put);
            builder.add(&k, b"val").expect("add");
        }
        builder.finish().expect("finish");

        let stats = Arc::new(Statistics::new());
        let reader = SSTableReader::open(
            &fs,
            &path,
            SSTableOpenOptions {
                statistics: Some(Arc::clone(&stats)),
                ..SSTableOpenOptions::default()
            },
        )
        .expect("open");

        let ro = ReadOptions::default();
        for i in 0..200u32 {
            let res = reader
                .get(&ro, format!("absent-{i:04}").as_bytes(), 1)
                .expect("get");
            assert_eq!(res, SstLookup::NotFound);
        }
        assert!(stats.snapshot().bloom_useful > 180);
    }

    #[test]
    fn reader_cache_fill_and_pin_behavior() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("cache.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder = SSTableBuilder::new(
            writer,
            SSTableBuilderOptions {
                block_size: 128,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("builder");
        for i in 0..50u32 {
            let k = encode_internal_key(format!("ck-{i:04}").as_bytes(), 1, ValueType::Put);
            builder.add(&k, b"cache-payload").expect("add");
        }
        builder.finish().expect("finish");

        let stats = Arc::new(Statistics::new());
        let block_cache = BlockCache::new(
            BlockCacheConfig::with_capacity(1024 * 1024),
            Some(Arc::clone(&stats)),
        )
        .expect("cache");
        let table_cache = Arc::new(TableCache::new(16));

        let reader = SSTableReader::open(
            &fs,
            &path,
            SSTableOpenOptions {
                file_number: 7,
                block_cache: Some(Arc::clone(&block_cache)),
                block_cache_namespace: block_cache.new_namespace_id(),
                table_cache: Some(Arc::clone(&table_cache)),
                table_cache_namespace: table_cache.new_namespace_id(),
                statistics: Some(Arc::clone(&stats)),
                ..SSTableOpenOptions::default()
            },
        )
        .expect("open");

        let no_fill = ReadOptions {
            fill_cache: false,
            ..ReadOptions::default()
        };
        let _ = reader.get(&no_fill, b"ck-0001", 1).expect("get no fill");
        let insertions_before = block_cache.stats().insertions;

        let fill = ReadOptions::default();
        let _ = reader.get(&fill, b"ck-0001", 1).expect("get fill 1");
        let insertions_after = block_cache.stats().insertions;
        assert_eq!(insertions_after, insertions_before + 1);

        let _ = reader.get(&fill, b"ck-0001", 1).expect("get fill 2");
        assert!(block_cache.stats().hits >= 1);
    }

    #[test]
    fn reader_fault_fs_propagation() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fault_read.sst");
        let posix = Arc::new(PosixFs);
        let writer = posix.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        builder
            .add(&encode_internal_key(b"a", 1, ValueType::Put), b"val")
            .expect("add");
        builder.finish().expect("finish");

        let fault_fs = FaultFs::new(posix);
        let reader = SSTableReader::open(&fault_fs, &path, SSTableOpenOptions::default())
            .expect("open before fault");

        fault_fs.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: path.clone(),
            offset: 0,
            xor_mask: 0xff,
        }]);
        let err = reader
            .get(&ReadOptions::default(), b"a", 1)
            .expect_err("must fail corruption");
        assert!(matches!(err, Error::Corruption(_)));
    }

    #[test]
    fn sstable_reads_legacy_blocked_bloom_and_prefix_bloom() {
        struct TwoBytePrefix;
        impl crate::common::SliceTransform for TwoBytePrefix {
            fn name(&self) -> &str {
                "two_byte"
            }
            fn transform<'a>(&self, key: &'a [u8]) -> &'a [u8] {
                &key[..2.min(key.len())]
            }
            fn in_domain(&self, key: &[u8]) -> bool {
                key.len() >= 2
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let fs = PosixFs;

        // 1. 老版本 SSTable (BlockedBloom v1) 须可被默认 SSTableOpenOptions 正确读取
        let legacy_path = dir.path().join("legacy.sst");
        let w1 = fs.create_writable(&legacy_path).expect("w1");
        let mut b1 = SSTableBuilder::new(
            w1,
            SSTableBuilderOptions {
                filter_policy: Some(Arc::new(BlockedBloomFilterPolicy::default())),
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("b1");
        b1.add(&encode_internal_key(b"aa:1", 1, ValueType::Put), b"v1")
            .expect("add1");
        b1.finish().expect("finish1");
        let r1 = SSTableReader::open(&fs, &legacy_path, SSTableOpenOptions::default()).expect("r1");
        assert_eq!(
            r1.get(&ReadOptions::default(), b"aa:1", 1).expect("get1"),
            SstLookup::Found(Bytes::from_static(b"v1"))
        );
        assert_eq!(
            r1.get(&ReadOptions::default(), b"bb:1", 1).expect("miss1"),
            SstLookup::NotFound
        );

        // 2. 新版 SSTable 带 PrefixExtractor
        let pf_path = dir.path().join("prefix.sst");
        let w2 = fs.create_writable(&pf_path).expect("w2");
        let mut b2 = SSTableBuilder::new(
            w2,
            SSTableBuilderOptions {
                prefix_extractor: Some(Arc::new(TwoBytePrefix)),
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("b2");
        b2.add(&encode_internal_key(b"p1:a", 1, ValueType::Put), b"va")
            .expect("add2");
        b2.finish().expect("finish2");
        let r2 = SSTableReader::open(&fs, &pf_path, SSTableOpenOptions::default()).expect("r2");
        assert!(r2.prefix_may_match(b"p1"));
        assert!(!r2.prefix_may_match(b"p9"));
    }
}
