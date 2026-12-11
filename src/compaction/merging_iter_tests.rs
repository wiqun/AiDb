use tempfile::TempDir;

use super::*;
use crate::common::{FaultFs, FaultRule, FileSystem, PosixFs, encode_internal_key};
use crate::sstable::{
    SSTableBuilder, SSTableBuilderOptions, SSTableOpenOptions, SSTableReader, SstReaderCache,
    sst_path,
};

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
        SstTableOpener::new(
            dir.path().to_path_buf(),
            posix.clone(),
            SSTableOpenOptions::default(),
        ),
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
        SstTableOpener::new(
            dir.path().to_path_buf(),
            fault_fs,
            SSTableOpenOptions::default(),
        ),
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
        SstTableOpener::new(dir.path().to_path_buf(), posix.clone(), base_opts)
            .with_reader_cache(Arc::clone(&cache)),
        ReadOptions::default(),
    );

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
    let f1 = crate::compaction::output_writer::build_file_meta(
        10,
        b1.finish().expect("fin1"),
        "empty test SST",
    )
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
        SstTableOpener::new(
            dir.path().to_path_buf(),
            posix,
            SSTableOpenOptions::default(),
        ),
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

#[test]
fn merging_iter_heap_mode_12_streams_bidirectional_seek_and_error() {
    let dir = TempDir::new().expect("tempdir");
    let fs = Arc::new(PosixFs);

    let mut children: Vec<Box<dyn InternalIterator>> = Vec::with_capacity(12);
    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for s in 0..12u64 {
        let mut entries: Vec<(Vec<u8>, u64, Vec<u8>)> = Vec::new();
        for j in 0..8u64 {
            let key_num = (j * 3 + s) % 20;
            let k = format!("hk_{key_num:03}").into_bytes();
            let seq = 100 + s * 10 + j;
            let v = format!("val_{s}_{j}").into_bytes();
            entries.push((k, seq, v));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let path = sst_path(dir.path(), s + 1);
        let writer = fs.create_writable(&path).expect("create");
        let mut b = SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
        for (uk, seq, val) in &entries {
            let ik = encode_internal_key(uk, *seq, ValueType::Put);
            b.add(&ik, val).expect("add");
            expected.push((ik, val.clone()));
        }
        b.finish().expect("finish");
        let reader = SSTableReader::open(
            fs.as_ref(),
            &path,
            SSTableOpenOptions {
                file_number: s + 1,
                ..Default::default()
            },
        )
        .expect("open");
        children.push(Box::new(reader.iter(ReadOptions::default())));
    }
    expected.sort_by(|a, b| compare_internal_key(&a.0, &b.0));

    let mut miter = MergingIterator::new(children);
    miter.seek_to_first();
    let mut fwd = Vec::new();
    while miter.valid() {
        fwd.push((miter.key().to_vec(), miter.value().to_vec()));
        miter.next();
    }
    miter.status().expect("ok");
    assert_eq!(fwd, expected);

    miter.seek_to_last();
    let mut bwd = Vec::new();
    while miter.valid() {
        bwd.push((miter.key().to_vec(), miter.value().to_vec()));
        miter.prev();
    }
    miter.status().expect("ok");
    bwd.reverse();
    assert_eq!(bwd, expected);

    // seek 与双向翻转
    let mid = &expected[expected.len() / 2];
    miter.seek(&mid.0);
    assert!(miter.valid() && miter.key() == mid.0.as_slice());
    miter.next();
    let after = expected[expected.len() / 2 + 1].0.as_slice();
    assert!(miter.valid() && miter.key() == after);
    miter.prev();
    assert!(miter.valid() && miter.key() == mid.0.as_slice());
    miter.seek_for_prev(&mid.0);
    assert!(miter.valid() && miter.key() == mid.0.as_slice());

    // 注入单流错误并验证堆模式错误传播
    struct ErrIter;
    impl InternalIterator for ErrIter {
        fn valid(&self) -> bool {
            false
        }
        fn seek_to_first(&mut self) {}
        fn seek_to_last(&mut self) {}
        fn seek(&mut self, _target: &[u8]) {}
        fn seek_for_prev(&mut self, _target: &[u8]) {}
        fn next(&mut self) {}
        fn prev(&mut self) {}
        fn key(&self) -> &[u8] {
            &[]
        }
        fn value(&self) -> &[u8] {
            &[]
        }
        fn status(&self) -> Result<()> {
            Err(Error::Corruption("injected stream err".into()))
        }
    }
    let mut err_children: Vec<Box<dyn InternalIterator>> = (0..5)
        .map(|_| Box::new(ErrIter) as Box<dyn InternalIterator>)
        .collect();
    err_children.push(Box::new(ErrIter));
    let mut err_miter = MergingIterator::new(err_children);
    err_miter.seek_to_first();
    assert!(!err_miter.valid());
    assert!(err_miter.status().is_err());
}
