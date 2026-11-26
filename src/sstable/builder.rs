//! `SSTableBuilder` 在线落盘构建器与 `SstFileWriter` 外部 `seq = 0` SST 生成器.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

use crate::common::{
    CompressionType, Error, FileSystem, MAX_SEQUENCE, RangeTombstone, Result, SequenceNumber,
    ValueType, WritableFile, compare_internal_key, encode_internal_key, extract_sequence,
    extract_user_key, extract_value_type,
};
use crate::sstable::block::{BlockBuilder, find_short_successor, find_shortest_separator};
use crate::sstable::filter::{BlockedBloomFilterPolicy, FilterPolicy};
use crate::sstable::format::{BlockHandle, Footer, write_block};
use crate::sstable::properties::{
    FILTER_BLOCK_PREFIX, PROPERTIES_BLOCK_NAME, RANGE_DEL_BLOCK_NAME, SstProperties,
    encode_range_dels,
};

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
            filter_policy: Some(Arc::new(BlockedBloomFilterPolicy::default())),
            creation_time: 0,
            oldest_key_time: 0,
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
    filter_keys: Vec<Vec<u8>>,
    last_filter_user_key: Vec<u8>,
    range_tombstones: Vec<RangeTombstone>,
    smallest_key: Option<Vec<u8>>,
    largest_key: Option<Vec<u8>>,
    smallest_seqno: SequenceNumber,
    largest_seqno: SequenceNumber,
    has_seqno: bool,
    properties: SstProperties,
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
            last_key: Vec::new(),
            filter_keys: Vec::new(),
            last_filter_user_key: Vec::new(),
            range_tombstones: Vec::new(),
            smallest_key: None,
            largest_key: None,
            smallest_seqno: 0,
            largest_seqno: 0,
            has_seqno: false,
            properties,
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
            let sep = find_shortest_separator(&self.last_key, internal_key);
            let mut handle_buf = Vec::with_capacity(20);
            prev_handle.encode_to(&mut handle_buf);
            self.index_block.add(&sep, &handle_buf);
        }

        self.update_bounds_with_internal_key(internal_key, seq);
        self.record_entry_stats(internal_key, value, vtype);

        if self.options.filter_policy.is_some() {
            let user_key = extract_user_key(internal_key);
            if self.last_filter_user_key.as_slice() != user_key {
                self.last_filter_user_key.clear();
                self.last_filter_user_key.extend_from_slice(user_key);
                self.filter_keys.push(user_key.to_vec());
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
        if let Some(last_handle) = self.pending_index_handle.take() {
            let succ = find_short_successor(&self.last_key);
            let mut handle_buf = Vec::with_capacity(20);
            last_handle.encode_to(&mut handle_buf);
            self.index_block.add(&succ, &handle_buf);
        }

        let metaindex_handle = self.write_meta_blocks()?;

        let index_bytes =
            std::mem::replace(&mut self.index_block, BlockBuilder::new(1, false)).finish();
        let (index_handle, _) = write_block(
            self.writer.as_mut(),
            self.offset,
            &index_bytes,
            CompressionType::None,
        )?;
        self.offset += index_handle.total_disk_size();
        self.properties.index_size = index_handle.size;

        let footer = Footer {
            metaindex_handle,
            index_handle,
        };
        let footer_bytes = footer.encode()?;
        self.writer.write_all(&footer_bytes)?;
        self.offset += footer_bytes.len() as u64;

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

    fn flush_data_block(&mut self) -> Result<()> {
        let block = std::mem::replace(
            &mut self.data_block,
            BlockBuilder::new(
                self.options.block_restart_interval,
                self.options.enable_block_hash_index,
            ),
        );
        let raw = block.finish();
        let (handle, _) = write_block(
            self.writer.as_mut(),
            self.offset,
            &raw,
            self.options.compression,
        )?;
        self.offset += handle.total_disk_size();
        self.properties.data_size += handle.size;
        self.pending_index_handle = Some(handle);
        Ok(())
    }

    fn write_meta_blocks(&mut self) -> Result<BlockHandle> {
        let mut meta_entries: Vec<(String, BlockHandle)> = Vec::new();

        if let Some(policy) = &self.options.filter_policy
            && !self.filter_keys.is_empty()
        {
            let refs: Vec<&[u8]> = self.filter_keys.iter().map(Vec::as_slice).collect();
            let filter_bytes = policy.create_filter(&refs);
            let (handle, _) = write_block(
                self.writer.as_mut(),
                self.offset,
                &filter_bytes,
                CompressionType::None,
            )?;
            self.offset += handle.total_disk_size();
            self.properties.filter_size = handle.size;
            meta_entries.push((format!("{FILTER_BLOCK_PREFIX}{}", policy.name()), handle));
        }

        if !self.range_tombstones.is_empty() {
            let rt_bytes = encode_range_dels(&self.range_tombstones);
            let (handle, _) = write_block(
                self.writer.as_mut(),
                self.offset,
                &rt_bytes,
                CompressionType::None,
            )?;
            self.offset += handle.total_disk_size();
            meta_entries.push((RANGE_DEL_BLOCK_NAME.to_string(), handle));
        }

        self.properties.smallest_seqno = self.smallest_seqno;
        self.properties.largest_seqno = self.largest_seqno;
        let prop_bytes = self.properties.encode();
        let (prop_handle, _) = write_block(
            self.writer.as_mut(),
            self.offset,
            &prop_bytes,
            CompressionType::None,
        )?;
        self.offset += prop_handle.total_disk_size();
        meta_entries.push((PROPERTIES_BLOCK_NAME.to_string(), prop_handle));

        meta_entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut metaindex = BlockBuilder::new(1, false);
        for (name, handle) in meta_entries {
            let mut hbuf = Vec::with_capacity(20);
            handle.encode_to(&mut hbuf);
            metaindex.add(name.as_bytes(), &hbuf);
        }

        let metaindex_bytes = metaindex.finish();
        let (metaindex_handle, _) = write_block(
            self.writer.as_mut(),
            self.offset,
            &metaindex_bytes,
            CompressionType::None,
        )?;
        self.offset += metaindex_handle.total_disk_size();
        Ok(metaindex_handle)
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
        if !self.has_seqno {
            self.smallest_seqno = seq;
            self.largest_seqno = seq;
            self.has_seqno = true;
        } else {
            self.smallest_seqno = self.smallest_seqno.min(seq);
            self.largest_seqno = self.largest_seqno.max(seq);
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
    last_user_key: Option<Vec<u8>>,
}

impl SstFileWriter {
    pub fn open(fs: &dyn FileSystem, path: &Path, options: SSTableBuilderOptions) -> Result<Self> {
        let writer = fs.create_writable(path)?;
        let builder = SSTableBuilder::new(writer, options)?;
        Ok(Self {
            path: path.to_path_buf(),
            builder,
            last_user_key: None,
        })
    }

    pub fn put(&mut self, user_key: &[u8], value: &[u8]) -> Result<()> {
        self.check_user_key_order(user_key)?;
        let ik = encode_internal_key(user_key, 0, ValueType::Put);
        self.builder.add(&ik, value)
    }

    pub fn delete(&mut self, user_key: &[u8]) -> Result<()> {
        self.check_user_key_order(user_key)?;
        let ik = encode_internal_key(user_key, 0, ValueType::Delete);
        self.builder.add(&ik, &[])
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

    fn check_user_key_order(&mut self, user_key: &[u8]) -> Result<()> {
        if let Some(prev) = &self.last_user_key
            && prev.as_slice() >= user_key
        {
            return Err(Error::InvalidArgument(
                "SstFileWriter requires strictly increasing user keys".into(),
            ));
        }
        self.last_user_key = Some(user_key.to_vec());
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
