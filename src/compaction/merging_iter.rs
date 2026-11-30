//! 非重叠层串联迭代器 (`LevelConcatIterator`) 与多路归并迭代器 (`MergingIterator`).

use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;

use crate::common::{
    Error, FileSystem, InternalIterator, MAX_SEQUENCE, ReadOptions, Result, ValueType,
    compare_internal_key, encode_internal_key_buffered, extract_user_key,
};
use crate::manifest::FileMetaData;
use crate::sstable::{
    SSTableIterator, SSTableOpenOptions, SSTableReader, SstReaderCache, sst_path,
};

/// 沿互不重叠且按 `smallest_user_key` 升序排列的 `L1+` SST 文件延迟打开并双向遍历.
pub struct LevelConcatIterator {
    files: Vec<Arc<FileMetaData>>,
    db_dir: PathBuf,
    fs: Arc<dyn FileSystem>,
    base_open_opts: SSTableOpenOptions,
    read_opts: ReadOptions,
    reader_cache: Option<Arc<SstReaderCache>>,
    file_idx: usize,
    current_iter: Option<SSTableIterator>,
    err: Option<Error>,
}

impl LevelConcatIterator {
    pub fn new(
        files: Vec<Arc<FileMetaData>>,
        db_dir: PathBuf,
        fs: Arc<dyn FileSystem>,
        base_open_opts: SSTableOpenOptions,
        read_opts: ReadOptions,
    ) -> Self {
        let len = files.len();
        Self {
            files,
            db_dir,
            fs,
            base_open_opts,
            read_opts,
            reader_cache: None,
            file_idx: len,
            current_iter: None,
            err: None,
        }
    }

    /// 绑定 `SstReaderCache`, 避免跨文件迭代重复打开 SST 与反复解码元数据块.
    pub fn with_reader_cache(mut self, cache: Arc<SstReaderCache>) -> Self {
        self.reader_cache = Some(cache);
        self
    }

    fn invalidate(&mut self) {
        self.file_idx = self.files.len();
        self.current_iter = None;
    }

    fn open_file_at(&mut self, idx: usize) -> bool {
        if idx >= self.files.len() {
            self.invalidate();
            return false;
        }
        if self.file_idx == idx
            && self
                .current_iter
                .as_ref()
                .is_some_and(|it| it.status().is_ok())
        {
            return true;
        }
        let meta = &self.files[idx];
        let mut opts = self.base_open_opts.clone();
        opts.file_number = meta.file_number;
        opts.global_seqno = (meta.global_seqno != 0).then_some(meta.global_seqno);
        let path = sst_path(&self.db_dir, meta.file_number);
        let opened = match &self.reader_cache {
            Some(cache) => cache.get_or_open(meta.file_number, || {
                SSTableReader::open(self.fs.as_ref(), &path, opts)
            }),
            None => SSTableReader::open(self.fs.as_ref(), &path, opts),
        };
        match opened {
            Ok(reader) => {
                self.file_idx = idx;
                self.current_iter = Some(reader.iter(self.read_opts.clone()));
                true
            }
            Err(e) => {
                self.err = Some(e);
                self.invalidate();
                false
            }
        }
    }

    fn skip_forward(&mut self) {
        while self.file_idx < self.files.len() {
            if let Some(it) = &self.current_iter {
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            let next_idx = self.file_idx + 1;
            if !self.open_file_at(next_idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek_to_first();
            }
        }
    }

    fn skip_backward(&mut self) {
        while self.file_idx < self.files.len() {
            if let Some(it) = &self.current_iter {
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            if self.file_idx == 0 {
                self.invalidate();
                return;
            }
            let prev_idx = self.file_idx - 1;
            if !self.open_file_at(prev_idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek_to_last();
            }
        }
    }
}

impl InternalIterator for LevelConcatIterator {
    fn valid(&self) -> bool {
        self.err.is_none()
            && self
                .current_iter
                .as_ref()
                .is_some_and(InternalIterator::valid)
    }

    fn seek_to_first(&mut self) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        if self.open_file_at(0)
            && let Some(it) = &mut self.current_iter
        {
            it.seek_to_first();
        }
        self.skip_forward();
    }

    fn seek_to_last(&mut self) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        let last = self.files.len() - 1;
        if self.open_file_at(last)
            && let Some(it) = &mut self.current_iter
        {
            it.seek_to_last();
        }
        self.skip_backward();
    }

    fn seek(&mut self, target: &[u8]) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        let target_user = extract_user_key(target);
        let mut idx = self
            .files
            .partition_point(|f| f.largest_user_key() < target_user);
        while idx < self.files.len() {
            if !self.open_file_at(idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek(target);
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            idx += 1;
        }
        self.invalidate();
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.seek(target);
        if !self.valid() {
            if self.err.is_none() {
                self.seek_to_last();
            }
        } else if compare_internal_key(self.key(), target) == Ordering::Greater {
            self.prev();
        }
    }

    fn next(&mut self) {
        if !self.valid() {
            return;
        }
        if let Some(it) = &mut self.current_iter {
            it.next();
        }
        self.skip_forward();
    }

    fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        if let Some(it) = &mut self.current_iter {
            it.prev();
        }
        self.skip_backward();
    }

    fn key(&self) -> &[u8] {
        self.current_iter
            .as_ref()
            .map_or(&[], InternalIterator::key)
    }

    fn value(&self) -> &[u8] {
        self.current_iter
            .as_ref()
            .map_or(&[], InternalIterator::value)
    }

    fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(clone_error(e));
        }
        if let Some(it) = &self.current_iter {
            it.status()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Reverse,
}

/// 聚合多路 `InternalIterator` 按 `compare_internal_key` 有序输出.
pub struct MergingIterator {
    children: Vec<Box<dyn InternalIterator>>,
    current_idx: Option<usize>,
    direction: Direction,
    err: Option<Error>,
}

impl MergingIterator {
    pub fn new(children: Vec<Box<dyn InternalIterator>>) -> Self {
        Self {
            children,
            current_idx: None,
            direction: Direction::Forward,
            err: None,
        }
    }

    fn find_smallest(&mut self) {
        let mut best: Option<usize> = None;
        for (idx, child) in self.children.iter().enumerate() {
            if !child.valid() {
                if let Err(e) = child.status() {
                    self.err = Some(e);
                    self.current_idx = None;
                    return;
                }
                continue;
            }
            if let Some(b) = best {
                if compare_internal_key(child.key(), self.children[b].key()) == Ordering::Less {
                    best = Some(idx);
                }
            } else {
                best = Some(idx);
            }
        }
        self.current_idx = best;
    }

    fn find_largest(&mut self) {
        let mut best: Option<usize> = None;
        for (idx, child) in self.children.iter().enumerate() {
            if !child.valid() {
                if let Err(e) = child.status() {
                    self.err = Some(e);
                    self.current_idx = None;
                    return;
                }
                continue;
            }
            if let Some(b) = best {
                if compare_internal_key(child.key(), self.children[b].key()) == Ordering::Greater {
                    best = Some(idx);
                }
            } else {
                best = Some(idx);
            }
        }
        self.current_idx = best;
    }

    fn finish_single_child(&mut self) {
        let child = &self.children[0];
        if child.valid() {
            self.current_idx = Some(0);
        } else {
            self.current_idx = None;
            if let Err(e) = child.status() {
                self.err = Some(e);
            }
        }
    }

    fn reposition_others_for_forward(&mut self, cur_idx: usize, cur_key: &[u8]) {
        for (idx, child) in self.children.iter_mut().enumerate() {
            if idx == cur_idx {
                continue;
            }
            child.seek(cur_key);
            if child.valid() && compare_internal_key(child.key(), cur_key) == Ordering::Equal {
                child.next();
            }
        }
    }

    fn reposition_others_for_reverse(&mut self, cur_idx: usize, cur_key: &[u8]) {
        for (idx, child) in self.children.iter_mut().enumerate() {
            if idx == cur_idx {
                continue;
            }
            child.seek(cur_key);
            if child.valid() {
                child.prev();
            } else {
                child.seek_to_last();
            }
        }
    }
}

impl InternalIterator for MergingIterator {
    fn valid(&self) -> bool {
        self.err.is_none() && self.current_idx.is_some()
    }

    fn seek_to_first(&mut self) {
        self.err = None;
        self.direction = Direction::Forward;
        if self.children.len() == 1 {
            self.children[0].seek_to_first();
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_to_first();
        }
        self.find_smallest();
    }

    fn seek_to_last(&mut self) {
        self.err = None;
        self.direction = Direction::Reverse;
        if self.children.len() == 1 {
            self.children[0].seek_to_last();
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_to_last();
        }
        self.find_largest();
    }

    fn seek(&mut self, target: &[u8]) {
        self.err = None;
        self.direction = Direction::Forward;
        if self.children.len() == 1 {
            self.children[0].seek(target);
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek(target);
        }
        self.find_smallest();
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.err = None;
        self.direction = Direction::Reverse;
        if self.children.len() == 1 {
            self.children[0].seek_for_prev(target);
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_for_prev(target);
        }
        self.find_largest();
    }

    fn next(&mut self) {
        let Some(cur_idx) = self.current_idx else {
            return;
        };
        if self.children.len() == 1 {
            self.direction = Direction::Forward;
            self.children[0].next();
            self.finish_single_child();
            return;
        }
        if self.direction != Direction::Forward {
            let cur_key = self.children[cur_idx].key().to_vec();
            self.reposition_others_for_forward(cur_idx, &cur_key);
            self.direction = Direction::Forward;
        }
        self.children[cur_idx].next();
        self.find_smallest();
    }

    fn prev(&mut self) {
        let Some(cur_idx) = self.current_idx else {
            return;
        };
        if self.children.len() == 1 {
            self.direction = Direction::Reverse;
            self.children[0].prev();
            self.finish_single_child();
            return;
        }
        if self.direction != Direction::Reverse {
            let cur_key = self.children[cur_idx].key().to_vec();
            self.reposition_others_for_reverse(cur_idx, &cur_key);
            self.direction = Direction::Reverse;
        }
        self.children[cur_idx].prev();
        self.find_largest();
    }

    fn key(&self) -> &[u8] {
        self.current_idx.map_or(&[], |idx| self.children[idx].key())
    }

    fn value(&self) -> &[u8] {
        self.current_idx
            .map_or(&[], |idx| self.children[idx].value())
    }

    fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(clone_error(e));
        }
        for child in &self.children {
            child.status()?;
        }
        Ok(())
    }
}

/// 生成用于 seek `user_key` 起始位置的最小 `InternalKey` (`seq = MAX_SEQUENCE`).
pub(crate) fn seek_user_key_start<F, R>(user_key: &[u8], f: F) -> R
where
    F: FnOnce(&[u8]) -> R,
{
    encode_internal_key_buffered(user_key, MAX_SEQUENCE, ValueType::Put, f)
}

fn clone_error(err: &Error) -> Error {
    match err {
        Error::Io(io_err) => Error::Io(std::io::Error::new(io_err.kind(), io_err.to_string())),
        Error::Corruption(msg) => Error::Corruption(msg.clone()),
        Error::Busy(msg) => Error::Busy(msg.clone()),
        Error::NotFound => Error::NotFound,
        Error::InvalidArgument(msg) => Error::InvalidArgument(msg.clone()),
        Error::InvalidState(msg) => Error::InvalidState(msg.clone()),
        Error::ColumnFamilyDropped(cf) => Error::ColumnFamilyDropped(*cf),
        Error::BackgroundError(msg) => Error::BackgroundError(msg.clone()),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::common::{FaultFs, FaultRule, PosixFs, encode_internal_key};
    use crate::sstable::{SSTableBuilder, SSTableBuilderOptions};

    fn write_test_sst(
        fs: &dyn FileSystem,
        dir: &std::path::Path,
        file_num: u64,
        entries: &[(&[u8], u64, &[u8])],
    ) -> Arc<FileMetaData> {
        let path = sst_path(dir, file_num);
        let writer = fs.create_writable(&path).expect("create");
        let mut builder =
            SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        for &(uk, seq, val) in entries {
            let ik = encode_internal_key(uk, seq, ValueType::Put);
            builder.add(&ik, val).expect("add");
        }
        let out = builder.finish().expect("finish");
        Arc::new(FileMetaData {
            file_number: file_num,
            file_size: out.file_size,
            smallest_key: out.smallest_key.expect("min"),
            largest_key: out.largest_key.expect("max"),
            num_entries: out.num_entries,
            num_deletions: 0,
            num_range_deletions: 0,
            num_merge_operands: 0,
            creation_time_secs: 0,
            global_seqno: 0,
            has_range_tombstones: false,
        })
    }

    #[test]
    fn merging_iter_merges_multiple_streams_and_versions() {
        let dir = TempDir::new().expect("tempdir");
        let fs = Arc::new(PosixFs);
        let f1 = write_test_sst(
            fs.as_ref(),
            dir.path(),
            1,
            &[(b"a", 20, b"a20"), (b"c", 10, b"c10")],
        );
        let f2 = write_test_sst(
            fs.as_ref(),
            dir.path(),
            2,
            &[(b"a", 30, b"a30"), (b"b", 15, b"b15")],
        );
        let f3 = write_test_sst(
            fs.as_ref(),
            dir.path(),
            3,
            &[(b"b", 25, b"b25"), (b"d", 5, b"d5")],
        );

        let children: Vec<Box<dyn InternalIterator>> = [f1, f2, f3]
            .into_iter()
            .map(|m| {
                let p = sst_path(dir.path(), m.file_number);
                let r = SSTableReader::open(
                    fs.as_ref(),
                    &p,
                    SSTableOpenOptions {
                        file_number: m.file_number,
                        ..SSTableOpenOptions::default()
                    },
                )
                .expect("open");
                Box::new(r.iter(ReadOptions::default())) as Box<dyn InternalIterator>
            })
            .collect();

        let mut miter = MergingIterator::new(children);
        miter.seek_to_first();
        let mut forward = Vec::new();
        while miter.valid() {
            forward.push(miter.value().to_vec());
            miter.next();
        }
        miter.status().expect("ok");
        assert_eq!(
            forward,
            vec![
                b"a30".to_vec(),
                b"a20".to_vec(),
                b"b25".to_vec(),
                b"b15".to_vec(),
                b"c10".to_vec(),
                b"d5".to_vec(),
            ]
        );

        miter.seek_to_last();
        let mut backward = Vec::new();
        while miter.valid() {
            backward.push(miter.value().to_vec());
            miter.prev();
        }
        miter.status().expect("ok");
        forward.reverse();
        assert_eq!(backward, forward);
    }

    #[test]
    fn level_concat_iter_crosses_files_and_propagates_errors() {
        let dir = TempDir::new().expect("tempdir");
        let posix = Arc::new(PosixFs);
        let f1 = write_test_sst(posix.as_ref(), dir.path(), 1, &[(b"a", 1, b"1")]);
        let f2 = write_test_sst(posix.as_ref(), dir.path(), 2, &[(b"m", 1, b"2")]);
        let f3 = write_test_sst(posix.as_ref(), dir.path(), 3, &[(b"z", 1, b"3")]);

        let mut concat = LevelConcatIterator::new(
            vec![f1.clone(), f2.clone(), f3.clone()],
            dir.path().to_path_buf(),
            posix.clone(),
            SSTableOpenOptions::default(),
            ReadOptions::default(),
        );
        concat.seek_to_first();
        let mut vals = Vec::new();
        while concat.valid() {
            vals.push(concat.value().to_vec());
            concat.next();
        }
        assert_eq!(vals, vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]);

        seek_user_key_start(b"m", |target| concat.seek(target));
        assert!(concat.valid());
        assert_eq!(concat.value(), b"2");
        concat.prev();
        assert!(concat.valid());
        assert_eq!(concat.value(), b"1");

        let fault_fs = Arc::new(FaultFs::new(posix));
        let bad_path = sst_path(dir.path(), 2);
        fault_fs.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: bad_path,
            offset: 0,
            xor_mask: 0xff,
        }]);
        let mut bad_concat = LevelConcatIterator::new(
            vec![f1, f2, f3],
            dir.path().to_path_buf(),
            fault_fs,
            SSTableOpenOptions::default(),
            ReadOptions::default(),
        );
        bad_concat.seek_to_first();
        assert!(bad_concat.valid());
        bad_concat.next();
        assert!(!bad_concat.valid());
        assert!(bad_concat.status().is_err());
    }

    #[test]
    fn level_concat_iter_uses_reader_cache_and_isolates_global_seqno() {
        let dir = TempDir::new().expect("tempdir");
        let posix = Arc::new(PosixFs);
        let mut f1 = (*write_test_sst(posix.as_ref(), dir.path(), 11, &[(b"a", 0, b"va")])).clone();
        f1.global_seqno = 50;
        let f2 = write_test_sst(posix.as_ref(), dir.path(), 12, &[(b"b", 10, b"vb")]);
        let cache = Arc::new(SstReaderCache::new(16));

        let base_opts = SSTableOpenOptions {
            global_seqno: Some(50),
            ..Default::default()
        };
        let mut concat = LevelConcatIterator::new(
            vec![Arc::new(f1), f2],
            dir.path().to_path_buf(),
            posix.clone(),
            base_opts,
            ReadOptions::default(),
        )
        .with_reader_cache(Arc::clone(&cache));

        concat.seek_to_first();
        assert!(concat.valid());
        assert_eq!(crate::common::extract_sequence(concat.key()).unwrap(), 50);
        concat.next();
        assert!(concat.valid());
        assert_eq!(crate::common::extract_sequence(concat.key()).unwrap(), 10);

        // 反向回到已缓存文件应命中 SstReaderCache
        let _ = posix.remove_file(&sst_path(dir.path(), 11));
        concat.prev();
        assert!(concat.valid());
        assert_eq!(concat.value(), b"va");
    }

    #[test]
    fn level_concat_seek_and_seek_for_prev_across_shared_boundary_key() {
        let dir = TempDir::new().expect("tempdir");
        let posix = Arc::new(PosixFs);
        let p1 = sst_path(dir.path(), 10);
        let mut b1 = SSTableBuilder::new(
            posix.create_writable(&p1).expect("w1"),
            SSTableBuilderOptions::default(),
        )
        .expect("b1");
        b1.add(&encode_internal_key(b"k007", 50, ValueType::Put), b"v7")
            .expect("add1");
        b1.add_range_tombstone(crate::common::RangeTombstone {
            start: bytes::Bytes::from_static(b"k002"),
            end: bytes::Bytes::from_static(b"k008"),
            sequence: 50,
        })
        .expect("rt1");
        let f1 = crate::compaction::output_writer::build_file_meta(10, b1.finish().expect("fin1"))
            .expect("meta1");
        let f2 = write_test_sst(
            posix.as_ref(),
            dir.path(),
            11,
            &[
                (b"k008", 100, b"v8_new"),
                (b"k008", 60, b"v8_mid"),
                (b"k008", 40, b"v8_old"),
            ],
        );
        let mut concat = LevelConcatIterator::new(
            vec![f1, f2],
            dir.path().to_path_buf(),
            posix,
            SSTableOpenOptions::default(),
            ReadOptions::default(),
        );
        for (seq, expect) in [(60, &b"v8_mid"[..]), (70, &b"v8_mid"[..])] {
            concat.seek(&encode_internal_key(b"k008", seq, ValueType::Put));
            assert!(concat.valid() && concat.value() == expect);
        }
        for (seq, expect) in [
            (70, &b"v8_new"[..]),
            (60, &b"v8_mid"[..]),
            (120, &b"v7"[..]),
        ] {
            concat.seek_for_prev(&encode_internal_key(b"k008", seq, ValueType::Put));
            assert!(concat.valid() && concat.value() == expect);
        }
    }
}
