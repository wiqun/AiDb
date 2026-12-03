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
        }
    }
}

impl SSTableBuilderOptions {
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
            Some(Arc::new(BlockedBloom2FilterPolicy::default()))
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
        self.writer.sync_all()?;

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

        if let Some(policy) = self.options.filter_policy.clone()
            && !self.filter_key_ends.is_empty()
        {
            let filter_bytes =
                build_filter_from_buf(&*policy, &self.filter_key_buf, &self.filter_key_ends);
            let handle = self.write_encoded_block(&filter_bytes, CompressionType::None)?;
            self.properties.filter_size = handle.size;
            meta_entries.push((format!("{FILTER_BLOCK_PREFIX}{}", policy.name()), handle));

            if !self.prefix_key_ends.is_empty() {
                let pf_bytes =
                    build_filter_from_buf(&*policy, &self.prefix_key_buf, &self.prefix_key_ends);
                let pf_handle = self.write_encoded_block(&pf_bytes, CompressionType::None)?;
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

fn build_filter_from_buf(policy: &dyn FilterPolicy, buf: &[u8], ends: &[usize]) -> Vec<u8> {
    let mut refs: Vec<&[u8]> = Vec::with_capacity(ends.len());
    let mut start = 0usize;
    for &end in ends {
        refs.push(&buf[start..end]);
        start = end;
    }
    policy.create_filter(&refs)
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
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;
    use crate::common::{FaultFs, FaultRule, PosixFs, ReadOptions};
    use crate::sstable::reader::{SSTableOpenOptions, SSTableReader, SstLookup};

    #[test]
    fn builder_rejects_out_of_order_or_duplicate_keys() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("order.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

        let kb10 = encode_internal_key(b"b", 10, ValueType::Put);
        builder.add(&kb10, b"v1").expect("add b@10");

        let ka10 = encode_internal_key(b"a", 10, ValueType::Put);
        assert!(matches!(
            builder.add(&ka10, b"v"),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            builder.add(&kb10, b"v"),
            Err(Error::InvalidArgument(_))
        ));

        let kb9 = encode_internal_key(b"b", 9, ValueType::Put);
        builder.add(&kb9, b"v2").expect("add b@9");
        let out = builder.finish().expect("finish");
        assert_eq!(out.num_entries, 2);
    }

    #[test]
    fn builder_empty_table_and_state_machine_guards() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("empty.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        let out = builder.finish().expect("empty finish");
        assert_eq!(out.num_entries, 0);
        assert!(out.file_size >= 48);

        let reader =
            SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open empty sst");
        assert_eq!(reader.properties().num_entries, 0);
    }

    #[test]
    fn builder_range_tombstone_expands_key_bounds() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("rt.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

        builder
            .add(&encode_internal_key(b"m", 10, ValueType::Put), b"vm")
            .expect("add m");
        builder
            .add(&encode_internal_key(b"n", 11, ValueType::Put), b"vn")
            .expect("add n");
        builder
            .add_range_tombstone(RangeTombstone {
                start: Bytes::from_static(b"a"),
                end: Bytes::from_static(b"z"),
                sequence: 20,
            })
            .expect("add rt");

        let out = builder.finish().expect("finish");
        assert_eq!(
            out.smallest_key.as_deref().map(extract_user_key),
            Some(b"a".as_slice())
        );
        assert_eq!(
            out.largest_key.as_deref().map(extract_user_key),
            Some(b"z".as_slice())
        );
        assert_eq!(out.properties.num_range_deletions, 1);
    }

    #[test]
    fn sst_file_writer_generates_seq_zero_sst() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("ext.sst");
        let fs = PosixFs;
        let mut writer = SstFileWriter::open(
            &fs,
            &path,
            SSTableBuilderOptions {
                block_size: 128,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("open");

        writer.put(b"k001", b"v1").expect("put k001");
        assert!(matches!(
            writer.put(b"k001", b"dup"),
            Err(Error::InvalidArgument(_))
        ));
        writer.delete(b"k002").expect("del k002");
        for i in 3..40u32 {
            writer
                .put(format!("k{i:03}").as_bytes(), b"payload-value")
                .expect("put");
        }
        let info = writer.finish().expect("finish");
        assert_eq!(info.num_entries, 39);
        assert_eq!(info.smallest_user_key, Some(Bytes::from_static(b"k001")));

        let reader = SSTableReader::open(
            &fs,
            &path,
            SSTableOpenOptions {
                global_seqno: Some(42),
                ..SSTableOpenOptions::default()
            },
        )
        .expect("open reader");
        assert_eq!(
            reader
                .get(&ReadOptions::default(), b"k001", 42)
                .expect("get k001"),
            SstLookup::Found(Bytes::from_static(b"v1"))
        );
        assert_eq!(
            reader
                .get(&ReadOptions::default(), b"k001", 41)
                .expect("get k001 old"),
            SstLookup::NotFound
        );
    }

    #[test]
    fn builder_propagates_fault_fs_sync_error() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fault.sst");
        let fault_fs = FaultFs::new(Arc::new(PosixFs));
        fault_fs.set_rules(vec![FaultRule::FailOnSync {
            path_prefix: path.clone(),
        }]);
        let writer = fault_fs.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        builder
            .add(&encode_internal_key(b"a", 1, ValueType::Put), b"v")
            .expect("add");
        let err = builder.finish().expect_err("must fail sync");
        assert!(matches!(err, Error::Io(_)));
    }
}
