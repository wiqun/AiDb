//! `SSTableReader` 并发安全点查, 元数据常驻缓存与 `global_seqno` 透明映射.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;

use bytes::Bytes;

use crate::cache::{BlockCache, BlockPriority, CacheKey, PinGuard, TableCache};
use crate::common::{
    Error, FileSystem, FragmentedRangeTombstones, InternalIterator, RandomAccessFile, ReadOptions,
    ReadSpan, Result, SequenceNumber, Statistics, ValueType, encode_internal_key_buffered,
    extract_sequence, extract_user_key, extract_value_type,
};
use crate::sstable::block::Block;
use crate::sstable::filter::{BlockedBloom2FilterPolicy, FilterPolicy};
use crate::sstable::format::{
    BlockHandle, FOOTER_ENCODED_LENGTH, Footer, checked_block_total_len, decode_raw_block_owned,
    read_block,
};
use crate::sstable::iterator::SSTableIterator;
use crate::sstable::properties::SstProperties;
use crate::sstable::readahead::{
    INITIAL_READAHEAD_SIZE, MAX_READAHEAD_SIZE, READAHEAD_TRIGGER_COUNT, SeqReadahead,
};
use crate::sstable::reader_open::{load_high_pri_block, load_meta_blocks, open_sst_file};

/// 点查返回值 (`PointLookup` 别名, `operands` 按写入从旧到新排列).
pub type SstLookup = crate::common::PointLookup;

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

impl SSTableOpenOptions {
    /// 基于基础打开配置绑定具体 SST 文件编号与 `global_seqno`.
    pub fn with_file(&self, file_number: u64, global_seqno: SequenceNumber) -> Self {
        let mut opts = self.clone();
        opts.file_number = file_number;
        opts.global_seqno = (global_seqno != 0).then_some(global_seqno);
        opts
    }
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
        let index_block = Block::from_bytes_with_restart_interval(index_bytes, 1)?;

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

        self.read_data_block_from_file(handle, read_opts)
    }

    /// 跳过 `BlockCache` 查找直接读盘解析 `DataBlock`, 按需回填缓存 (避免 Miss 二次探测).
    fn read_data_block_from_file(
        &self,
        handle: BlockHandle,
        read_opts: &ReadOptions,
    ) -> Result<Arc<Block>> {
        let raw = read_block(self.file.as_ref(), handle, read_opts.verify_checksums)?;
        let block = Arc::new(Block::from_bytes(raw.clone())?);
        if read_opts.fill_cache
            && let Some(cache) = &self.block_cache
        {
            let key = CacheKey {
                namespace_id: self.block_cache_namespace,
                file_number: self.file_number,
                block_offset: handle.offset,
            };
            cache.insert_parsed(key, raw, Arc::clone(&block), BlockPriority::Data);
        }
        Ok(block)
    }

    /// 带自适应批量顺序预读的 `DataBlock` 读取 (零影响点查热路径, 遇错回退精确单块读).
    pub(crate) fn read_data_block_with_readahead<F>(
        &self,
        handle: BlockHandle,
        read_opts: &ReadOptions,
        ra: &mut SeqReadahead,
        spans: &mut Vec<ReadSpan>,
        collect_upcoming: F,
    ) -> Result<Arc<Block>>
    where
        F: FnOnce(usize, &mut Vec<ReadSpan>),
    {
        let total_len = checked_block_total_len(handle)?;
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

        if let Some(raw) = ra.take_prefetched(handle.offset, total_len) {
            let payload = decode_raw_block_owned(raw, handle.offset, read_opts.verify_checksums)?;
            let block = Arc::new(Block::from_bytes(payload.clone())?);
            if read_opts.fill_cache
                && let Some(cache) = &self.block_cache
            {
                cache.insert_parsed(key, payload, Arc::clone(&block), BlockPriority::Data);
            }
            ra.expected_next_offset = next_off;
            return Ok(block);
        }

        if handle.offset == ra.expected_next_offset {
            ra.seq_misses = ra.seq_misses.saturating_add(1);
        } else {
            ra.seq_misses = 0;
            ra.readahead_size = INITIAL_READAHEAD_SIZE;
            ra.clear_prefetched();
        }

        if ra.seq_misses >= READAHEAD_TRIGGER_COUNT {
            let budget = ra.readahead_size.max(total_len);
            collect_upcoming(budget, spans);
            if spans.is_empty() {
                spans.push(ReadSpan::new(handle.offset, total_len));
            }
            let results = self.file.read_multi_at(spans);
            let mut any_ok = false;
            for (result, &span) in results.into_iter().zip(spans.iter()) {
                if let Ok(raw) = result
                    && raw.len() == span.len
                {
                    any_ok = true;
                    ra.store_prefetched(span.offset, span.len, raw);
                }
            }
            if any_ok {
                ra.readahead_size = (ra.readahead_size * 2).min(MAX_READAHEAD_SIZE);
            }
            if let Some(raw) = ra.take_prefetched(handle.offset, total_len) {
                let payload =
                    decode_raw_block_owned(raw, handle.offset, read_opts.verify_checksums)?;
                let block = Arc::new(Block::from_bytes(payload.clone())?);
                if read_opts.fill_cache
                    && let Some(cache) = &self.block_cache
                {
                    cache.insert_parsed(key, payload, Arc::clone(&block), BlockPriority::Data);
                }
                ra.expected_next_offset = next_off;
                return Ok(block);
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
        let range_del_seq = self.range_tombstones.max_covering_seq(user_key, read_seq);

        if let (Some(policy), Some(filter)) = (&self.filter_policy, &self.filter_data)
            && !policy.key_may_match(user_key, filter)
        {
            if let Some(stats) = &self.statistics {
                stats.bloom_useful.fetch_add(1, AtomicOrdering::Relaxed);
            }
            return Ok(range_del_fallback(range_del_seq));
        }

        let target_packed = (!(read_seq << 8) & !0xff) | u64::from(ValueType::Put as u8);
        let Some(handle) = self
            .index_block
            .find_index_handle_parts(user_key, target_packed)?
        else {
            return Ok(range_del_fallback(range_del_seq));
        };

        enum GetPointHit {
            Done(SstLookup),
            Merge,
        }

        let cache_key = CacheKey {
            namespace_id: self.block_cache_namespace,
            file_number: self.file_number,
            block_offset: handle.offset,
        };
        let mut cached_res: Option<Result<Option<GetPointHit>>> = None;
        let lookup_block = |data_block: &Block| -> Result<Option<GetPointHit>> {
            data_block.seek_internal_point_parts(
                user_key,
                target_packed,
                self.global_seqno,
                |k, v| {
                    if extract_user_key(k) != user_key {
                        return Ok(GetPointHit::Done(range_del_fallback(range_del_seq)));
                    }
                    let point_seq = extract_sequence(k)?;
                    if range_del_seq.is_some_and(|rseq| point_seq < rseq) {
                        return Ok(GetPointHit::Done(SstLookup::Deleted));
                    }
                    match extract_value_type(k)? {
                        ValueType::Put => Ok(GetPointHit::Done(SstLookup::Found(v))),
                        ValueType::Delete | ValueType::RangeDelete => {
                            Ok(GetPointHit::Done(SstLookup::Deleted))
                        }
                        ValueType::Merge => Ok(GetPointHit::Merge),
                    }
                },
            )
        };

        if let Some(cache) = &self.block_cache {
            match cache.with_parsed::<Block, _>(&cache_key, BlockPriority::Data, lookup_block) {
                Ok(res) => cached_res = Some(res),
                Err(Some(raw)) => {
                    let block = Block::from_bytes(raw)?;
                    cached_res = Some(lookup_block(&block));
                }
                Err(None) => {}
            }
        }
        let hit = match cached_res {
            Some(res) => res?,
            None => {
                let data_block = self.read_data_block_from_file(handle, read_opts)?;
                lookup_block(&data_block)?
            }
        };

        match hit {
            Some(GetPointHit::Done(res)) => {
                if matches!(res, SstLookup::NotFound) {
                    self.record_bloom_fp();
                }
                Ok(res)
            }
            Some(GetPointHit::Merge) => {
                self.collect_merge_chain(read_opts, user_key, read_seq, range_del_seq)
            }
            None => {
                self.record_bloom_fp();
                Ok(range_del_fallback(range_del_seq))
            }
        }
    }

    fn collect_merge_chain(
        &self,
        read_opts: &ReadOptions,
        user_key: &[u8],
        read_seq: SequenceNumber,
        range_del_seq: Option<SequenceNumber>,
    ) -> Result<SstLookup> {
        let result =
            self.collect_merge_chain_with(user_key, read_seq, range_del_seq, |handle| {
                Ok(Some(self.read_data_block(handle, read_opts)?))
            })?;
        result.ok_or_else(|| Error::InvalidState("merge chain deferred on sync path".into()))
    }

    fn collect_merge_chain_with<F>(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
        range_del_seq: Option<SequenceNumber>,
        mut load_block: F,
    ) -> Result<Option<SstLookup>>
    where
        F: FnMut(BlockHandle) -> Result<Option<Arc<Block>>>,
    {
        let mut operands = Vec::new();
        let mut index_iter = self.index_block.iter(true, None);
        encode_internal_key_buffered(user_key, read_seq, ValueType::Put, |t| index_iter.seek(t));
        index_iter.status()?;

        let mut first_block = true;
        while index_iter.valid() {
            let (handle, _) = BlockHandle::decode_from(index_iter.value())?;
            let Some(block) = load_block(handle)? else {
                return Ok(None);
            };
            let mut data_iter = block.iter(true, self.global_seqno);
            if first_block {
                encode_internal_key_buffered(user_key, read_seq, ValueType::Put, |t| {
                    data_iter.seek(t);
                });
                first_block = false;
            } else {
                data_iter.seek_to_first();
            }
            data_iter.status()?;

            while data_iter.valid() {
                let k = data_iter.key();
                if extract_user_key(k) != user_key {
                    operands.reverse();
                    return Ok(Some(finish_merge_without_base(operands, range_del_seq)));
                }
                let seq = extract_sequence(k)?;
                if seq > read_seq {
                    data_iter.next();
                    continue;
                }
                if range_del_seq.is_some_and(|r| seq < r) {
                    operands.reverse();
                    return Ok(Some(SstLookup::MergeWithDeletion { operands }));
                }
                match extract_value_type(k)? {
                    ValueType::Merge => operands.push(Bytes::copy_from_slice(data_iter.value())),
                    ValueType::Put => {
                        operands.reverse();
                        return Ok(Some(SstLookup::MergeWithBase {
                            base: Bytes::copy_from_slice(data_iter.value()),
                            operands,
                        }));
                    }
                    ValueType::Delete | ValueType::RangeDelete => {
                        operands.reverse();
                        return Ok(Some(SstLookup::MergeWithDeletion { operands }));
                    }
                }
                data_iter.next();
            }
            data_iter.status()?;
            index_iter.next();
        }
        index_iter.status()?;

        operands.reverse();
        Ok(Some(finish_merge_without_base(operands, range_del_seq)))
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

fn finish_merge_without_base(
    operands: Vec<Bytes>,
    range_del_seq: Option<SequenceNumber>,
) -> SstLookup {
    if range_del_seq.is_some() {
        SstLookup::MergeWithDeletion { operands }
    } else {
        SstLookup::MergePartial { operands }
    }
}

#[path = "reader_batch.rs"]
mod batch;
pub(crate) use batch::{BatchedSstGet, SstPreparedPoint};

#[cfg(test)]
#[path = "reader_tests.rs"]
mod tests;
