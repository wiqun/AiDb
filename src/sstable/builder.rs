//! `SSTableBuilder` 在线落盘构建器与 `SstFileWriter` 外部 `seq = 0` SST 生成器.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

use crate::common::{
    CompressionType, Error, FileSystem, MAX_SEQUENCE, RangeTombstone, Result, SequenceNumber,
    SliceTransform, ValueType, WritableFile, compare_internal_key, encode_internal_key,
    extract_sequence, extract_user_key, extract_value_type,
};
use crate::sstable::block::{BlockBuilder, find_short_successor, find_shortest_separator_into};
use crate::sstable::filter::{BlockedBloom2FilterPolicy, FilterPolicy};
use crate::sstable::format::{BlockHandle, Footer, append_encoded_block};
use crate::sstable::properties::{
    FILTER_BLOCK_PREFIX, PREFIX_FILTER_BLOCK_PREFIX, PROPERTIES_BLOCK_NAME, RANGE_DEL_BLOCK_NAME,
    SstProperties, encode_range_dels,
};

const WRITE_BUF_FLUSH_THRESHOLD: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuilderState {
    Building,
    Finished,
    Abandoned,
}

/// `SSTableBuilder` 构建配置.
#[derive(Clone)]
pub struct SSTableBuilderOptions {
    pub cf_id: u32,
    pub block_size: usize,
    pub block_restart_interval: usize,
    pub enable_block_hash_index: bool,
    pub compression: CompressionType,
    pub filter_policy: Option<Arc<dyn FilterPolicy>>,
    pub prefix_extractor: Option<Arc<dyn SliceTransform>>,
    pub creation_time: u64,
    pub oldest_key_time: u64,
    pub use_fsync: bool,
}

impl Default for SSTableBuilderOptions {
    fn default() -> Self {
        Self {
            cf_id: 0,
            block_size: 4096,
            block_restart_interval: 16,
            enable_block_hash_index: true,
            compression: CompressionType::Lz4,
            filter_policy: Some(Arc::new(BlockedBloom2FilterPolicy::default())),
            prefix_extractor: None,
            creation_time: 0,
            oldest_key_time: 0,
            use_fsync: false,
        }
    }
}

impl SSTableBuilderOptions {
    /// 设置落盘时是否使用 `sync_all` (`fsync`), 默认 `false` (`sync_data` / `fdatasync`).
    pub fn with_use_fsync(mut self, use_fsync: bool) -> Self {
        self.use_fsync = use_fsync;
        self
    }

    /// 从 `ColumnFamilyOptions` 与目标层号构造 `SSTableBuilderOptions`.
    pub fn from_cf_options(
        cf_id: u32,
        level: usize,
        cf: &crate::common::ColumnFamilyOptions,
        now_secs: u64,
    ) -> Self {
        let compression = cf
            .compression_per_level
            .get(level)
            .copied()
            .unwrap_or(cf.compression);
        let filter_policy: Option<Arc<dyn FilterPolicy>> = if cf.bloom_false_positive_rate > 0.0 {
            Some(Arc::new(
                BlockedBloom2FilterPolicy::from_false_positive_rate(cf.bloom_false_positive_rate),
            ))
        } else {
            None
        };
        Self {
            cf_id,
            block_size: cf.block_size,
            block_restart_interval: cf.block_restart_interval,
            enable_block_hash_index: cf.enable_block_hash_index,
            compression,
            filter_policy,
            prefix_extractor: cf.prefix_extractor.clone(),
            creation_time: now_secs,
            oldest_key_time: now_secs,
            use_fsync: false,
        }
    }
}

/// `SSTableBuilder::finish` 输出的物理与逻辑摘要.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstBuildOutput {
    pub file_size: u64,
    pub num_entries: u64,
    pub smallest_key: Option<Bytes>,
    pub largest_key: Option<Bytes>,
    pub smallest_seqno: SequenceNumber,
    pub largest_seqno: SequenceNumber,
    pub properties: SstProperties,
}

/// 在线 SSTable 流式构建器.
pub struct SSTableBuilder {
    writer: Box<dyn WritableFile>,
    options: SSTableBuilderOptions,
    state: BuilderState,
    offset: u64,
    data_block: BlockBuilder,
    index_block: BlockBuilder,
    pending_index_handle: Option<BlockHandle>,
    last_key: Vec<u8>,
    filter_key_buf: Vec<u8>,
    filter_key_ends: Vec<usize>,
    prefix_key_buf: Vec<u8>,
    prefix_key_ends: Vec<usize>,
    filter_hashes: Vec<(u64, u64)>,
    prefix_hashes: Vec<(u64, u64)>,
    last_prefix: Vec<u8>,
    use_streaming_filter: bool,
    ik_scratch: Vec<u8>,
    range_tombstones: Vec<RangeTombstone>,
    smallest_key: Option<Vec<u8>>,
    largest_key: Option<Vec<u8>>,
    has_point_keys: bool,
    smallest_seqno: SequenceNumber,
    largest_seqno: SequenceNumber,
    has_seqno: bool,
    properties: SstProperties,
    write_buf: Vec<u8>,
    compress_buf: Vec<u8>,
    sep_buf: Vec<u8>,
    handle_buf: Vec<u8>,
}

impl SSTableBuilder {
    /// 基于已打开的 `WritableFile` 创建构建器.
    pub fn new(writer: Box<dyn WritableFile>, options: SSTableBuilderOptions) -> Result<Self> {
        options.compression.validate_supported()?;
        let filter_policy_name = options
            .filter_policy
            .as_ref()
            .map(|p| p.name().to_string())
            .unwrap_or_default();
        let compression_name = format!("{:?}", options.compression).to_lowercase();
        let properties = SstProperties {
            cf_id: options.cf_id,
            creation_time: options.creation_time,
            oldest_key_time: options.oldest_key_time,
            filter_policy_name,
            compression_name,
            ..SstProperties::default()
        };

        let use_streaming_filter = options
            .filter_policy
            .as_ref()
            .is_some_and(|p| p.hash_key_for_filter(&[]).is_some());
        Ok(Self {
            writer,
            data_block: BlockBuilder::new(
                options.block_restart_interval,
                options.enable_block_hash_index,
            ),
            index_block: BlockBuilder::new(1, false),
            options,
            state: BuilderState::Building,
            offset: 0,
            pending_index_handle: None,
            last_key: Vec::with_capacity(64),
            filter_key_buf: Vec::new(),
            filter_key_ends: Vec::new(),
            prefix_key_buf: Vec::new(),
            prefix_key_ends: Vec::new(),
            filter_hashes: Vec::new(),
            prefix_hashes: Vec::new(),
            last_prefix: Vec::new(),
            use_streaming_filter,
            ik_scratch: Vec::with_capacity(64),
            range_tombstones: Vec::new(),
            smallest_key: None,
            largest_key: None,
            has_point_keys: false,
            smallest_seqno: 0,
            largest_seqno: 0,
            has_seqno: false,
            properties,
            write_buf: Vec::with_capacity(WRITE_BUF_FLUSH_THRESHOLD + 8192),
            compress_buf: Vec::new(),
            sep_buf: Vec::with_capacity(64),
            handle_buf: Vec::with_capacity(20),
        })
    }

    /// 估算当前已写入文件的累计字节数 (含缓冲未刷写块).
    pub fn file_size(&self) -> u64 {
        self.offset + self.data_block.estimated_size() as u64
    }

    pub fn num_entries(&self) -> u64 {
        self.properties.num_entries
    }

    /// 零分配组装 `(user_key, seq, vtype)` 追加一条严格递增记录.
    pub fn add_parts(
        &mut self,
        user_key: &[u8],
        seq: SequenceNumber,
        vtype: ValueType,
        value: &[u8],
    ) -> Result<()> {
        let mut ik = std::mem::take(&mut self.ik_scratch);
        ik.clear();
        ik.reserve(user_key.len() + 8);
        ik.extend_from_slice(user_key);
        let packed = (!(seq << 8) & !0xff) | u64::from(vtype as u8);
        ik.extend_from_slice(&packed.to_be_bytes());
        let res = self.add(&ik, value);
        self.ik_scratch = ik;
        res
    }

    /// 追加一条严格递增的 `InternalKey` 记录.
    pub fn add(&mut self, internal_key: &[u8], value: &[u8]) -> Result<()> {
        if self.state != BuilderState::Building {
            return Err(Error::InvalidState("SSTableBuilder is not building".into()));
        }
        if internal_key.len() < 8 {
            return Err(Error::InvalidArgument(
                "internal_key must be at least 8 bytes".into(),
            ));
        }
        let seq = extract_sequence(internal_key)?;
        let vtype = extract_value_type(internal_key)?;

        if !self.last_key.is_empty()
            && compare_internal_key(&self.last_key, internal_key) != Ordering::Less
        {
            return Err(Error::InvalidArgument(
                "keys added to SSTableBuilder must be strictly increasing".into(),
            ));
        }

        if let Some(prev_handle) = self.pending_index_handle.take() {
            find_shortest_separator_into(&self.last_key, internal_key, &mut self.sep_buf);
            self.handle_buf.clear();
            prev_handle.encode_to(&mut self.handle_buf);
            self.index_block.add(&self.sep_buf, &self.handle_buf);
        }

        if !self.has_point_keys {
            self.has_point_keys = true;
            if self
                .smallest_key
                .as_ref()
                .is_none_or(|cur| compare_internal_key(internal_key, cur) == Ordering::Less)
            {
                self.smallest_key = Some(internal_key.to_vec());
            }
        }
        self.note_seqno(seq);
        self.record_entry_stats(internal_key, value, vtype);

        if self.options.filter_policy.is_some() {
            let user_key = extract_user_key(internal_key);
            if self.use_streaming_filter {
                self.record_streaming_filter(user_key);
            } else {
                append_dedup_key(
                    &mut self.filter_key_buf,
                    &mut self.filter_key_ends,
                    user_key,
                );
                if let Some(extractor) = &self.options.prefix_extractor
                    && extractor.in_domain(user_key)
                {
                    let prefix = extractor.transform(user_key);
                    append_dedup_key(&mut self.prefix_key_buf, &mut self.prefix_key_ends, prefix);
                }
            }
        }

        self.data_block.add(internal_key, value);
        self.last_key.clear();
        self.last_key.extend_from_slice(internal_key);

        if self.data_block.estimated_size() >= self.options.block_size {
            self.flush_data_block()?;
        }
        Ok(())
    }

    /// 添加区间删除墓碑并扩张 `smallest_key` / `largest_key` 全局边界.
    pub fn add_range_tombstone(&mut self, tombstone: RangeTombstone) -> Result<()> {
        if self.state != BuilderState::Building {
            return Err(Error::InvalidState("SSTableBuilder is not building".into()));
        }
        if tombstone.start >= tombstone.end {
            return Err(Error::InvalidArgument(
                "range tombstone start must be strictly less than end".into(),
            ));
        }
        let start_ik =
            encode_internal_key(&tombstone.start, tombstone.sequence, ValueType::RangeDelete);
        let end_ik = encode_internal_key(&tombstone.end, MAX_SEQUENCE, ValueType::RangeDelete);
        self.update_bounds_with_internal_key(&start_ik, tombstone.sequence);
        self.update_bounds_with_internal_key(&end_ik, tombstone.sequence);

        self.properties.num_range_deletions += 1;
        self.range_tombstones.push(tombstone);
        Ok(())
    }

    /// 刷写全部残留数据块, 元数据块与 48B `Footer` 并落盘 `sync_all`.
    pub fn finish(mut self) -> Result<SstBuildOutput> {
        if self.state != BuilderState::Building {
            return Err(Error::InvalidState("SSTableBuilder is not building".into()));
        }
        self.state = BuilderState::Finished;

        if !self.data_block.is_empty() {
            self.flush_data_block()?;
        }
        if self.has_point_keys
            && !self.last_key.is_empty()
            && self
                .largest_key
                .as_ref()
                .is_none_or(|cur| compare_internal_key(&self.last_key, cur) == Ordering::Greater)
        {
            self.largest_key = Some(self.last_key.clone());
        }
        if let Some(last_handle) = self.pending_index_handle.take() {
            let succ = find_short_successor(&self.last_key);
            self.handle_buf.clear();
            last_handle.encode_to(&mut self.handle_buf);
            self.index_block.add(&succ, &self.handle_buf);
        }

        let metaindex_handle = self.write_meta_blocks()?;

        let index_bytes =
            std::mem::replace(&mut self.index_block, BlockBuilder::new(1, false)).finish();
        let index_handle = self.write_encoded_block(&index_bytes, CompressionType::None)?;
        self.properties.index_size = index_handle.size;

        let footer = Footer {
            metaindex_handle,
            index_handle,
        };
        let footer_bytes = footer.encode()?;
        self.write_buf.extend_from_slice(&footer_bytes);
        self.offset += footer_bytes.len() as u64;

        self.flush_write_buf()?;
        self.writer.flush()?;
        if self.options.use_fsync {
            self.writer.sync_all()?;
        } else {
            self.writer.sync_data()?;
        }

        Ok(SstBuildOutput {
            file_size: self.offset,
            num_entries: self.properties.num_entries,
            smallest_key: self.smallest_key.map(Bytes::from),
            largest_key: self.largest_key.map(Bytes::from),
            smallest_seqno: self.smallest_seqno,
            largest_seqno: self.largest_seqno,
            properties: self.properties,
        })
    }

    /// 放弃构建 (不落盘 Footer).
    pub fn abandon(mut self) {
        self.state = BuilderState::Abandoned;
    }

    fn flush_write_buf(&mut self) -> Result<()> {
        if !self.write_buf.is_empty() {
            self.writer.write_all(&self.write_buf)?;
            self.write_buf.clear();
        }
        Ok(())
    }

    fn write_encoded_block(
        &mut self,
        raw: &[u8],
        compression: CompressionType,
    ) -> Result<BlockHandle> {
        let (handle, _) = append_encoded_block(
            raw,
            compression,
            &mut self.compress_buf,
            &mut self.write_buf,
            self.offset,
        )?;
        self.offset += handle.total_disk_size();
        if self.write_buf.len() >= WRITE_BUF_FLUSH_THRESHOLD {
            self.flush_write_buf()?;
        }
        Ok(handle)
    }

    fn flush_data_block(&mut self) -> Result<()> {
        let comp = self.options.compression;
        let offset = self.offset;
        let raw = self.data_block.finish_slice();
        let (handle, _) = append_encoded_block(
            raw,
            comp,
            &mut self.compress_buf,
            &mut self.write_buf,
            offset,
        )?;
        self.data_block.reset();
        self.offset += handle.total_disk_size();
        self.properties.data_size += handle.size;
        self.pending_index_handle = Some(handle);
        if self.write_buf.len() >= WRITE_BUF_FLUSH_THRESHOLD {
            self.flush_write_buf()?;
        }
        Ok(())
    }

    fn write_meta_blocks(&mut self) -> Result<BlockHandle> {
        let mut meta_entries: Vec<(String, BlockHandle)> = Vec::new();

        if let Some(policy) = self.options.filter_policy.clone() {
            let f_bytes = build_filter_payload(
                policy.as_ref(),
                self.use_streaming_filter,
                &self.filter_hashes,
                &self.filter_key_buf,
                &self.filter_key_ends,
            );
            if let Some(bytes) = f_bytes {
                let handle = self.write_encoded_block(&bytes, CompressionType::None)?;
                self.properties.filter_size = handle.size;
                meta_entries.push((format!("{FILTER_BLOCK_PREFIX}{}", policy.name()), handle));
            }
            let pf_bytes = build_filter_payload(
                policy.as_ref(),
                self.use_streaming_filter,
                &self.prefix_hashes,
                &self.prefix_key_buf,
                &self.prefix_key_ends,
            );
            if let Some(bytes) = pf_bytes {
                let pf_handle = self.write_encoded_block(&bytes, CompressionType::None)?;
                self.properties.filter_size += pf_handle.size;
                meta_entries.push((
                    format!("{PREFIX_FILTER_BLOCK_PREFIX}{}", policy.name()),
                    pf_handle,
                ));
            }
        }

        if !self.range_tombstones.is_empty() {
            let rt_bytes = encode_range_dels(&self.range_tombstones);
            let handle = self.write_encoded_block(&rt_bytes, CompressionType::None)?;
            meta_entries.push((RANGE_DEL_BLOCK_NAME.to_string(), handle));
        }

        self.properties.smallest_seqno = self.smallest_seqno;
        self.properties.largest_seqno = self.largest_seqno;
        let prop_bytes = self.properties.encode();
        let prop_handle = self.write_encoded_block(&prop_bytes, CompressionType::None)?;
        meta_entries.push((PROPERTIES_BLOCK_NAME.to_string(), prop_handle));

        meta_entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut metaindex = BlockBuilder::new(1, false);
        for (name, handle) in meta_entries {
            self.handle_buf.clear();
            handle.encode_to(&mut self.handle_buf);
            metaindex.add(name.as_bytes(), &self.handle_buf);
        }

        let metaindex_bytes = metaindex.finish();
        self.write_encoded_block(&metaindex_bytes, CompressionType::None)
    }

    #[inline]
    fn note_seqno(&mut self, seq: SequenceNumber) {
        if !self.has_seqno {
            self.smallest_seqno = seq;
            self.largest_seqno = seq;
            self.has_seqno = true;
        } else {
            self.smallest_seqno = self.smallest_seqno.min(seq);
            self.largest_seqno = self.largest_seqno.max(seq);
        }
    }

    fn update_bounds_with_internal_key(&mut self, internal_key: &[u8], seq: SequenceNumber) {
        if self
            .smallest_key
            .as_ref()
            .is_none_or(|cur| compare_internal_key(internal_key, cur) == Ordering::Less)
        {
            self.smallest_key = Some(internal_key.to_vec());
        }
        if self
            .largest_key
            .as_ref()
            .is_none_or(|cur| compare_internal_key(internal_key, cur) == Ordering::Greater)
        {
            self.largest_key = Some(internal_key.to_vec());
        }
        self.note_seqno(seq);
    }

    fn record_streaming_filter(&mut self, user_key: &[u8]) {
        let Some(policy) = self.options.filter_policy.as_deref() else {
            return;
        };
        let is_dup = !self.last_key.is_empty() && extract_user_key(&self.last_key) == user_key;
        if !is_dup && let Some(h) = policy.hash_key_for_filter(user_key) {
            self.filter_hashes.push(h);
        }
        if let Some(extractor) = &self.options.prefix_extractor
            && extractor.in_domain(user_key)
        {
            let prefix = extractor.transform(user_key);
            if self.prefix_hashes.is_empty() || self.last_prefix.as_slice() != prefix {
                self.last_prefix.clear();
                self.last_prefix.extend_from_slice(prefix);
                if let Some(h) = policy.hash_key_for_filter(prefix) {
                    self.prefix_hashes.push(h);
                }
            }
        }
    }

    fn record_entry_stats(&mut self, internal_key: &[u8], value: &[u8], vtype: ValueType) {
        self.properties.num_entries += 1;
        self.properties.raw_key_size += internal_key.len() as u64;
        self.properties.raw_value_size += value.len() as u64;
        match vtype {
            ValueType::Delete => self.properties.num_deletions += 1,
            ValueType::Merge => self.properties.num_merges += 1,
            ValueType::Put | ValueType::RangeDelete => {}
        }
    }
}

fn append_dedup_key(buf: &mut Vec<u8>, ends: &mut Vec<usize>, key: &[u8]) {
    let last = if ends.is_empty() {
        &[][..]
    } else {
        let n = ends.len();
        let start = if n >= 2 { ends[n - 2] } else { 0 };
        &buf[start..ends[n - 1]]
    };
    if ends.is_empty() || last != key {
        buf.extend_from_slice(key);
        ends.push(buf.len());
    }
}

fn build_filter_payload(
    policy: &dyn FilterPolicy,
    streaming: bool,
    hashes: &[(u64, u64)],
    buf: &[u8],
    ends: &[usize],
) -> Option<Vec<u8>> {
    if streaming {
        (!hashes.is_empty())
            .then(|| policy.create_filter_from_hashes(hashes))
            .flatten()
    } else if !ends.is_empty() {
        let mut refs: Vec<&[u8]> = Vec::with_capacity(ends.len());
        let mut start = 0usize;
        for &end in ends {
            refs.push(&buf[start..end]);
            start = end;
        }
        Some(policy.create_filter(&refs))
    } else {
        None
    }
}

/// 外部批量导入生成的 SST 文件元信息 (`seq = 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSstInfo {
    pub file_path: PathBuf,
    pub file_size: u64,
    pub num_entries: u64,
    pub smallest_user_key: Option<Bytes>,
    pub largest_user_key: Option<Bytes>,
    pub properties: SstProperties,
}

/// 离线生成 `seq = 0` 外部 SST 文件的写入器.
pub struct SstFileWriter {
    path: PathBuf,
    builder: SSTableBuilder,
    has_last_user_key: bool,
    last_user_key: Vec<u8>,
    ik_buf: Vec<u8>,
}

impl SstFileWriter {
    pub fn open(fs: &dyn FileSystem, path: &Path, options: SSTableBuilderOptions) -> Result<Self> {
        let writer = fs.create_writable(path)?;
        let builder = SSTableBuilder::new(writer, options)?;
        Ok(Self {
            path: path.to_path_buf(),
            builder,
            has_last_user_key: false,
            last_user_key: Vec::with_capacity(64),
            ik_buf: Vec::with_capacity(72),
        })
    }

    pub fn put(&mut self, user_key: &[u8], value: &[u8]) -> Result<()> {
        self.check_user_key_order(user_key)?;
        self.encode_zero_seq_key(user_key, ValueType::Put);
        self.builder.add(&self.ik_buf, value)
    }

    pub fn delete(&mut self, user_key: &[u8]) -> Result<()> {
        self.check_user_key_order(user_key)?;
        self.encode_zero_seq_key(user_key, ValueType::Delete);
        self.builder.add(&self.ik_buf, &[])
    }

    pub fn finish(self) -> Result<ExternalSstInfo> {
        let out = self.builder.finish()?;
        Ok(ExternalSstInfo {
            file_path: self.path,
            file_size: out.file_size,
            num_entries: out.num_entries,
            smallest_user_key: out
                .smallest_key
                .map(|k| Bytes::copy_from_slice(extract_user_key(&k))),
            largest_user_key: out
                .largest_key
                .map(|k| Bytes::copy_from_slice(extract_user_key(&k))),
            properties: out.properties,
        })
    }

    fn encode_zero_seq_key(&mut self, user_key: &[u8], vtype: ValueType) {
        self.ik_buf.clear();
        self.ik_buf.reserve(user_key.len() + 8);
        self.ik_buf.extend_from_slice(user_key);
        let packed = !0xffu64 | u64::from(vtype as u8);
        self.ik_buf.extend_from_slice(&packed.to_be_bytes());
    }

    fn check_user_key_order(&mut self, user_key: &[u8]) -> Result<()> {
        if self.has_last_user_key && self.last_user_key.as_slice() >= user_key {
            return Err(Error::InvalidArgument(
                "SstFileWriter requires strictly increasing user keys".into(),
            ));
        }
        self.last_user_key.clear();
        self.last_user_key.extend_from_slice(user_key);
        self.has_last_user_key = true;
        Ok(())
    }
}

#[cfg(test)]
#[path = "builder_tests.rs"]
mod tests;
