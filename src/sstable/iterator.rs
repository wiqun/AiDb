//! `'static` 生命周期的双向 `SSTableIterator`.

use std::sync::Arc;

use crate::common::{Error, InternalIterator, ReadOptions, ReadSpan, Result};
use crate::sstable::block::BlockIterator;
use crate::sstable::format::BlockHandle;
use crate::sstable::readahead::SeqReadahead;
use crate::sstable::reader::SSTableReader;

const MAX_PREFETCH_BLOCKS: usize = 64;

fn collect_upcoming_spans(index_iter: &BlockIterator, budget: usize, out: &mut Vec<ReadSpan>) {
    out.clear();
    let mut iter = index_iter.clone();
    let mut bytes = 0usize;
    while iter.valid() && out.len() < MAX_PREFETCH_BLOCKS {
        let Ok((handle, _)) = BlockHandle::decode_from(iter.value()) else {
            break;
        };
        let Ok(block_len) = usize::try_from(handle.total_disk_size()) else {
            break;
        };
        if !out.is_empty() && bytes.saturating_add(block_len) > budget {
            break;
        }
        out.push(ReadSpan::new(handle.offset, block_len));
        bytes = bytes.saturating_add(block_len);
        if bytes >= budget {
            break;
        }
        iter.next();
    }
}

/// SSTable 双向有序内部迭代器.
pub struct SSTableIterator {
    reader: Arc<SSTableReader>,
    read_opts: ReadOptions,
    index_iter: BlockIterator,
    data_iter: Option<BlockIterator>,
    current_handle: Option<BlockHandle>,
    readahead: SeqReadahead,
    prefetch_spans: Vec<ReadSpan>,
    err: Option<Error>,
}

impl SSTableIterator {
    pub(crate) fn new(reader: Arc<SSTableReader>, read_opts: ReadOptions) -> Self {
        let index_iter = reader.index_block().iter(true, None);
        Self {
            reader,
            read_opts,
            index_iter,
            data_iter: None,
            current_handle: None,
            readahead: SeqReadahead::new(),
            prefetch_spans: Vec::new(),
            err: None,
        }
    }

    fn clear_data_iter(&mut self) {
        self.data_iter = None;
        self.current_handle = None;
    }

    fn set_error(&mut self, err: Error) {
        self.err = Some(err);
        self.clear_data_iter();
    }

    fn init_data_block(&mut self) -> bool {
        if !self.index_iter.valid() {
            if let Err(e) = self.index_iter.status() {
                self.set_error(e);
            } else {
                self.clear_data_iter();
            }
            return false;
        }
        let handle = match BlockHandle::decode_from(self.index_iter.value()) {
            Ok((h, _)) => h,
            Err(e) => {
                self.set_error(e);
                return false;
            }
        };
        if self.current_handle == Some(handle) && self.data_iter.is_some() {
            return true;
        }
        let reader = &self.reader;
        let read_opts = &self.read_opts;
        let readahead = &mut self.readahead;
        let spans = &mut self.prefetch_spans;
        let index_iter = &self.index_iter;
        match reader.read_data_block_with_readahead(
            handle,
            read_opts,
            readahead,
            spans,
            |budget, out| collect_upcoming_spans(index_iter, budget, out),
        ) {
            Ok(block) => {
                self.current_handle = Some(handle);
                let gseq = self.reader.global_seqno();
                if let Some(di) = &mut self.data_iter {
                    di.reset((*block).clone(), true, gseq);
                } else {
                    self.data_iter = Some(block.iter(true, gseq));
                }
                true
            }
            Err(e) => {
                self.set_error(e);
                false
            }
        }
    }

    fn skip_empty_data_blocks_forward(&mut self) {
        loop {
            if let Some(di) = &self.data_iter
                && di.valid()
            {
                return;
            }
            if let Some(di) = &self.data_iter
                && let Err(e) = di.status()
            {
                self.set_error(e);
                return;
            }
            if !self.index_iter.valid() {
                self.clear_data_iter();
                return;
            }
            self.index_iter.next();
            if !self.init_data_block() {
                return;
            }
            if let Some(di) = &mut self.data_iter {
                di.seek_to_first();
            }
        }
    }

    fn skip_empty_data_blocks_backward(&mut self) {
        loop {
            if let Some(di) = &self.data_iter
                && di.valid()
            {
                return;
            }
            if let Some(di) = &self.data_iter
                && let Err(e) = di.status()
            {
                self.set_error(e);
                return;
            }
            if !self.index_iter.valid() {
                self.clear_data_iter();
                return;
            }
            self.index_iter.prev();
            if !self.init_data_block() {
                return;
            }
            if let Some(di) = &mut self.data_iter {
                di.seek_to_last();
            }
        }
    }
}

impl InternalIterator for SSTableIterator {
    fn valid(&self) -> bool {
        self.err.is_none() && self.data_iter.as_ref().is_some_and(InternalIterator::valid)
    }

    fn seek_to_first(&mut self) {
        self.err = None;
        self.index_iter.seek_to_first();
        if self.init_data_block()
            && let Some(di) = &mut self.data_iter
        {
            di.seek_to_first();
        }
        self.skip_empty_data_blocks_forward();
    }

    fn seek_to_last(&mut self) {
        self.err = None;
        self.readahead.on_non_sequential();
        self.index_iter.seek_to_last();
        if self.init_data_block()
            && let Some(di) = &mut self.data_iter
        {
            di.seek_to_last();
        }
        self.skip_empty_data_blocks_backward();
    }

    fn seek(&mut self, target: &[u8]) {
        self.err = None;
        self.readahead.on_non_sequential();
        self.index_iter.seek(target);
        if self.init_data_block()
            && let Some(di) = &mut self.data_iter
        {
            di.seek(target);
        }
        self.skip_empty_data_blocks_forward();
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.err = None;
        self.readahead.on_non_sequential();
        self.index_iter.seek(target);
        if self.init_data_block() {
            if let Some(di) = &mut self.data_iter {
                di.seek_for_prev(target);
            }
            if self.data_iter.as_ref().is_none_or(|d| !d.valid()) {
                self.skip_empty_data_blocks_backward();
            }
        } else if self.err.is_none() {
            self.seek_to_last();
        }
    }

    fn next(&mut self) {
        if !self.valid() {
            return;
        }
        if let Some(di) = &mut self.data_iter {
            di.next();
        }
        self.skip_empty_data_blocks_forward();
    }

    fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        self.readahead.on_non_sequential();
        if let Some(di) = &mut self.data_iter {
            di.prev();
        }
        self.skip_empty_data_blocks_backward();
    }

    fn key(&self) -> &[u8] {
        self.data_iter.as_ref().map_or(&[], InternalIterator::key)
    }

    fn value(&self) -> &[u8] {
        self.data_iter.as_ref().map_or(&[], InternalIterator::value)
    }

    fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(e.clone_error());
        }
        self.index_iter.status()?;
        if let Some(di) = &self.data_iter {
            di.status()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::common::test_util::RecordingFs;
    use crate::common::{
        FaultFs, FaultRule, FileSystem, PosixFs, ValueType, encode_internal_key, extract_sequence,
        extract_user_key,
    };
    use crate::sstable::builder::{SSTableBuilder, SSTableBuilderOptions, SstFileWriter};
    use crate::sstable::reader::SSTableOpenOptions;

    #[test]
    fn iterator_bidirectional_multi_block_traversal() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("multi.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("open");
        let mut builder = SSTableBuilder::new(
            writer,
            SSTableBuilderOptions {
                block_size: 96,
                block_restart_interval: 4,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("builder");

        let mut expected = Vec::new();
        for i in 0..80u32 {
            let k = encode_internal_key(
                format!("key-{i:04}").as_bytes(),
                1000 - u64::from(i),
                ValueType::Put,
            );
            let v = format!("value-payload-{i:04}").into_bytes();
            builder.add(&k, &v).expect("add");
            expected.push((k, v));
        }
        builder.finish().expect("finish");

        let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
        let mut iter = reader.iter(ReadOptions::default());

        iter.seek_to_first();
        for (k, v) in &expected {
            assert!(iter.valid());
            assert_eq!(iter.key(), k.as_slice());
            assert_eq!(iter.value(), v.as_slice());
            iter.next();
        }
        assert!(!iter.valid());
        iter.status().expect("forward ok");

        iter.seek_to_last();
        for (k, v) in expected.iter().rev() {
            assert!(iter.valid());
            assert_eq!(iter.key(), k.as_slice());
            assert_eq!(iter.value(), v.as_slice());
            iter.prev();
        }
        assert!(!iter.valid());
        iter.status().expect("backward ok");

        let target = encode_internal_key(b"key-0037", 9999, ValueType::Put);
        iter.seek(&target);
        assert!(iter.valid());
        assert_eq!(extract_user_key(iter.key()), b"key-0037");
        iter.prev();
        assert!(iter.valid());
        assert_eq!(extract_user_key(iter.key()), b"key-0036");
        iter.next();
        assert!(iter.valid());
        assert_eq!(extract_user_key(iter.key()), b"key-0037");

        let between = encode_internal_key(b"key-0037-mid", 1, ValueType::Put);
        iter.seek_for_prev(&between);
        assert!(iter.valid());
        assert_eq!(extract_user_key(iter.key()), b"key-0037");
    }

    #[test]
    fn reader_global_seqno_mapping_in_iter() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("gseq.sst");
        let fs = PosixFs;
        let mut writer =
            SstFileWriter::open(&fs, &path, SSTableBuilderOptions::default()).expect("open");
        for i in 0..20u32 {
            writer
                .put(format!("g-{i:03}").as_bytes(), b"val")
                .expect("put");
        }
        writer.finish().expect("finish");

        let reader = SSTableReader::open(
            &fs,
            &path,
            SSTableOpenOptions {
                global_seqno: Some(777),
                ..SSTableOpenOptions::default()
            },
        )
        .expect("open");
        let mut iter = reader.iter(ReadOptions::default());
        iter.seek_to_first();
        let mut count = 0usize;
        while iter.valid() {
            assert_eq!(extract_sequence(iter.key()).expect("seq"), 777);
            count += 1;
            iter.next();
        }
        assert_eq!(count, 20);
        iter.status().expect("ok");
    }

    #[test]
    fn iterator_fault_fs_propagation() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fault_iter.sst");
        let posix = Arc::new(PosixFs);
        let writer = posix.create_writable(&path).expect("open");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        builder
            .add(&encode_internal_key(b"a", 1, ValueType::Put), b"val")
            .expect("add");
        builder.finish().expect("finish");

        let fault_fs = FaultFs::new(posix);
        let reader =
            SSTableReader::open(&fault_fs, &path, SSTableOpenOptions::default()).expect("open");

        fault_fs.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: path.clone(),
            offset: 0,
            xor_mask: 0xff,
        }]);
        let mut iter = reader.iter(ReadOptions::default());
        iter.seek_to_first();
        assert!(!iter.valid());
        assert!(matches!(iter.status(), Err(Error::Corruption(_))));
    }

    #[test]
    fn iterator_sequential_readahead_and_fault_fallback() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("readahead.sst");
        let posix = Arc::new(PosixFs);
        let writer = posix.create_writable(&path).expect("open");
        let mut builder = SSTableBuilder::new(
            writer,
            SSTableBuilderOptions {
                block_size: 256,
                compression: crate::common::CompressionType::None,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("builder");

        let val = vec![b'R'; 128];
        for i in 0..300u32 {
            let k = encode_internal_key(format!("ra-{i:04}").as_bytes(), 10, ValueType::Put);
            builder.add(&k, &val).expect("add");
        }
        let out = builder.finish().expect("finish");
        assert!(out.file_size > 16 * 1024);

        let fault_fs = FaultFs::new(posix);
        let reader =
            SSTableReader::open(&fault_fs, &path, SSTableOpenOptions::default()).expect("open");
        let mut iter = reader.iter(ReadOptions {
            fill_cache: false,
            ..ReadOptions::default()
        });
        iter.seek_to_first();
        let mut count = 0u32;
        while iter.valid() {
            assert_eq!(
                extract_user_key(iter.key()),
                format!("ra-{count:04}").as_bytes()
            );
            count += 1;
            iter.next();
        }
        assert_eq!(count, 300);
        iter.status().expect("readahead scan ok");

        // 在文件后半段注入损坏: 前半段正常产出, 扫至损坏块时准确暴露 Error::Corruption
        fault_fs.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: path,
            offset: out.file_size / 2,
            xor_mask: 0xff,
        }]);
        let mut iter2 = reader.iter(ReadOptions {
            fill_cache: false,
            ..ReadOptions::default()
        });
        iter2.seek_to_first();
        let mut ok_before_err = 0u32;
        while iter2.valid() {
            ok_before_err += 1;
            iter2.next();
        }
        assert!(ok_before_err > 50 && ok_before_err < 300);
        assert!(matches!(iter2.status(), Err(Error::Corruption(_))));
    }

    #[test]
    fn sstable_iterator_reuses_block_iter_across_seek_and_direction_switches() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("reuse_iter.sst");
        let fs = PosixFs;
        let writer = fs.create_writable(&path).expect("create");
        let mut builder = SSTableBuilder::new(
            writer,
            SSTableBuilderOptions {
                block_size: 256,
                compression: crate::common::CompressionType::None,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("builder");

        let mut expected = Vec::new();
        for i in 0..80u32 {
            let k = encode_internal_key(format!("rk_{i:04}").as_bytes(), 10, ValueType::Put);
            let v = format!("rv_{i:04}_payload_padding").into_bytes();
            builder.add(&k, &v).expect("add");
            expected.push((k, v));
        }
        builder.finish().expect("finish");

        let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
        let mut it = reader.iter(ReadOptions::default());

        // 跨块 seek + next + seek_for_prev + prev + 越界再回跳
        it.seek(&encode_internal_key(b"rk_0035", 10, ValueType::Put));
        assert!(it.valid());
        assert_eq!(it.key(), expected[35].0.as_slice());
        it.next();
        assert_eq!(it.key(), expected[36].0.as_slice());

        it.seek_for_prev(&encode_internal_key(b"rk_0010", 5, ValueType::Put));
        assert!(it.valid());
        assert_eq!(it.key(), expected[10].0.as_slice());
        it.prev();
        assert_eq!(it.key(), expected[9].0.as_slice());

        it.seek(&encode_internal_key(b"rk_9999", 10, ValueType::Put));
        assert!(!it.valid());

        it.seek(&encode_internal_key(b"rk_0060", 10, ValueType::Put));
        assert!(it.valid());
        assert_eq!(it.key(), expected[60].0.as_slice());
        assert!(it.status().is_ok());
    }
    #[test]
    fn iterator_sequential_readahead_uses_batch_read_multi_at() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("batched_readahead.sst");
        let posix: Arc<dyn FileSystem> = Arc::new(PosixFs);
        let rec = Arc::new(RecordingFs::new(posix));
        let counters = rec.state();
        let writer = rec.create_writable(&path).expect("open");
        let mut builder = SSTableBuilder::new(
            writer,
            SSTableBuilderOptions {
                block_size: 256,
                compression: crate::common::CompressionType::None,
                ..SSTableBuilderOptions::default()
            },
        )
        .expect("builder");
        let val = vec![b'B'; 192];
        for i in 0..120u32 {
            let k = encode_internal_key(format!("br-{i:04}").as_bytes(), 10, ValueType::Put);
            builder.add(&k, &val).expect("add");
        }
        builder.finish().expect("finish");
        let reader =
            SSTableReader::open(rec.as_ref(), &path, SSTableOpenOptions::default()).expect("open");
        counters.reset();

        let mut iter = reader.iter(ReadOptions {
            fill_cache: false,
            ..ReadOptions::default()
        });
        iter.seek_to_first();
        let mut count = 0u32;
        while iter.valid() {
            assert_eq!(
                extract_user_key(iter.key()),
                format!("br-{count:04}").as_bytes()
            );
            count += 1;
            iter.next();
        }
        assert_eq!(count, 120);
        iter.status().expect("scan ok");
        assert!(
            counters
                .ra_batch_calls
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0,
            "forward readahead must submit file-level read_multi_at"
        );
        assert!(
            counters
                .ra_batch_max_spans
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 2,
            "forward readahead must collect multiple block spans per batch"
        );
    }
}
