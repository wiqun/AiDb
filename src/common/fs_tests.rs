use super::*;
use std::thread;

#[test]
fn posix_random_access_concurrent_and_eof() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let path = dir.path().join("data.bin");

    let mut wf = fs.create_writable(&path).unwrap();
    let payload: Vec<u8> = (0..16384u32).map(|i| (i & 0xff) as u8).collect();
    wf.write_all(&payload).unwrap();
    wf.sync_all().unwrap();
    drop(wf);

    let raf = fs.open_random_access(&path).unwrap();
    assert_eq!(raf.len().unwrap(), 16384);

    let handles: Vec<_> = (0..4)
        .map(|t| {
            let r = Arc::clone(&raf);
            let expected = payload.clone();
            thread::spawn(move || {
                let mut buf = vec![0u8; 1024];
                let off = (t * 4096) as u64;
                r.read_exact_at(off, &mut buf).unwrap();
                assert_eq!(buf, expected[off as usize..off as usize + 1024]);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let mut over = [0u8; 64];
    assert!(matches!(
        raf.read_exact_at(16350, &mut over),
        Err(Error::Io(_))
    ));

    let spans = [
        ReadSpan::new(0, 4),
        ReadSpan::new(4096, 3),
        ReadSpan::new(16350, 64),
    ];
    let out = raf.read_multi_at(&spans);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].as_ref().expect("span0").as_ref(), &[0, 1, 2, 3]);
    assert_eq!(out[1].as_ref().expect("span1").as_ref(), &[0, 1, 2]);
    assert!(matches!(out[2], Err(Error::Io(_))));
}

#[test]
fn posix_read_multi_at_coalesces_adjacent_and_overlapping_spans() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let path = dir.path().join("coalesce.bin");
    let mut wf = fs.create_writable(&path).unwrap();
    let payload: Vec<u8> = (0..16384u32).map(|i| (i & 0xff) as u8).collect();
    wf.write_all(&payload).unwrap();
    drop(wf);

    let raf = fs.open_random_access(&path).unwrap();
    let ordered = [
        ReadSpan::new(0, 4),
        ReadSpan::new(4, 4),
        ReadSpan::new(8, 2),
    ];
    let ordered_out = raf.read_multi_at(&ordered);
    assert_eq!(ordered_out[0].as_ref().unwrap().as_ref(), &payload[0..4]);
    assert_eq!(ordered_out[1].as_ref().unwrap().as_ref(), &payload[4..8]);
    assert_eq!(ordered_out[2].as_ref().unwrap().as_ref(), &payload[8..10]);

    let spans = [
        ReadSpan::new(0, 4),
        ReadSpan::new(4, 4),
        ReadSpan::new(2, 5),
        ReadSpan::new(4090, 8),
        ReadSpan::new(16350, 64),
        ReadSpan::new(8, 0),
        ReadSpan::new(100, 4),
    ];
    let out = raf.read_multi_at(&spans);
    assert_eq!(out.len(), spans.len());
    assert_eq!(out[0].as_ref().unwrap().as_ref(), &payload[0..4]);
    assert_eq!(out[1].as_ref().unwrap().as_ref(), &payload[4..8]);
    assert_eq!(out[2].as_ref().unwrap().as_ref(), &payload[2..7]);
    assert_eq!(out[3].as_ref().unwrap().as_ref(), &payload[4090..4098]);
    assert!(matches!(out[4], Err(Error::Io(_))));
    assert_eq!(out[5].as_ref().unwrap().as_ref(), b"");
    assert_eq!(out[6].as_ref().unwrap().as_ref(), &payload[100..104]);
}

#[test]
fn filesystem_read_multi_at_single_and_same_file_fast_paths() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let path = dir.path().join("fast.bin");
    let mut wf = fs.create_writable(&path).unwrap();
    wf.write_all(b"abcdefghij").unwrap();
    drop(wf);
    let file = fs.open_random_access(&path).unwrap();

    let single = [FileReadRequest {
        file: file.as_ref(),
        span: ReadSpan::new(2, 4),
    }];
    let out = fs.read_multi_at(&single);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].as_ref().unwrap().as_ref(), b"cdef");

    let same_file = [
        FileReadRequest {
            file: file.as_ref(),
            span: ReadSpan::new(0, 3),
        },
        FileReadRequest {
            file: file.as_ref(),
            span: ReadSpan::new(5, 2),
        },
        FileReadRequest {
            file: file.as_ref(),
            span: ReadSpan::new(8, 2),
        },
    ];
    let out = fs.read_multi_at(&same_file);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].as_ref().unwrap().as_ref(), b"abc");
    assert_eq!(out[1].as_ref().unwrap().as_ref(), b"fg");
    assert_eq!(out[2].as_ref().unwrap().as_ref(), b"ij");
}

#[test]
fn filesystem_read_multi_at_groups_files_and_preserves_order() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let p1 = dir.path().join("a.bin");
    let p2 = dir.path().join("b.bin");

    let mut wf1 = fs.create_writable(&p1).unwrap();
    wf1.write_all(b"abcdefgh").unwrap();
    drop(wf1);
    let mut wf2 = fs.create_writable(&p2).unwrap();
    wf2.write_all(b"12345678").unwrap();
    drop(wf2);

    let f1 = fs.open_random_access(&p1).unwrap();
    let f2 = fs.open_random_access(&p2).unwrap();
    let requests = [
        FileReadRequest {
            file: f1.as_ref(),
            span: ReadSpan::new(0, 3),
        },
        FileReadRequest {
            file: f2.as_ref(),
            span: ReadSpan::new(4, 2),
        },
        FileReadRequest {
            file: f1.as_ref(),
            span: ReadSpan::new(5, 2),
        },
    ];
    let out = fs.read_multi_at(&requests);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].as_ref().expect("r0").as_ref(), b"abc");
    assert_eq!(out[1].as_ref().expect("r1").as_ref(), b"56");
    assert_eq!(out[2].as_ref().expect("r2").as_ref(), b"fg");
}

#[test]
fn posix_lock_exclusive_and_rename_hard_link() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let lock_path = dir.path().join("LOCK");

    let guard = fs.lock_exclusive(&lock_path).unwrap();
    assert!(matches!(fs.lock_exclusive(&lock_path), Err(Error::Busy(_))));
    drop(guard);
    assert!(fs.lock_exclusive(&lock_path).is_ok());

    let tmp = dir.path().join("CURRENT.tmp");
    let cur = dir.path().join("CURRENT");
    let link = dir.path().join("CURRENT.link");
    let mut wf = fs.create_writable(&tmp).unwrap();
    wf.write_all(b"MANIFEST-000001\n").unwrap();
    wf.sync_all().unwrap();
    fs.rename(&tmp, &cur).unwrap();
    fs.sync_dir(dir.path()).unwrap();
    fs.hard_link(&cur, &link).unwrap();
    fs.remove_file(&cur).unwrap();

    let raf = fs.open_random_access(&link).unwrap();
    let mut buf = vec![0u8; 16];
    raf.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"MANIFEST-000001\n");
}

#[test]
fn posix_write_all_vectored_handles_empty_leading_and_multi_slices() {
    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let path = dir.path().join("vectored.bin");

    let s1 = vec![0x11u8; 1024];
    let s2 = vec![0x22u8; 32 * 1024];
    let s3 = vec![0x33u8; 9000];
    let iov = [
        IoSlice::new(&[]),
        IoSlice::new(&s1),
        IoSlice::new(&[]),
        IoSlice::new(&s2),
        IoSlice::new(&s3),
    ];

    let mut wf = fs.create_writable(&path).unwrap();
    wf.write_all_vectored(&iov).unwrap();
    wf.flush().unwrap();
    drop(wf);

    let actual = std::fs::read(&path).unwrap();
    let mut expected = Vec::with_capacity(s1.len() + s2.len() + s3.len());
    expected.extend_from_slice(&s1);
    expected.extend_from_slice(&s2);
    expected.extend_from_slice(&s3);
    assert_eq!(actual, expected);
}

#[test]
fn posix_allocate_prezeros_region_and_preserves_write_cursor() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    let path = dir.path().join("prealloc.bin");
    let len = 128 * 1024u64;
    let mut wf = fs.create_writable(&path).unwrap();
    wf.allocate(len).unwrap();
    // allocate 使用 pwrite 零填充, 文件游标必须保持在 0, 后续顺序写从头覆盖
    wf.write_all(b"header").unwrap();
    wf.sync_all().unwrap();
    drop(wf);

    let meta = std::fs::metadata(&path).unwrap();
    assert_eq!(meta.len(), len);
    assert_eq!(fs.metadata_len(&path).unwrap(), len);
    assert!(meta.blocks().saturating_mul(512) >= len);
    let raw = std::fs::read(&path).unwrap();
    assert_eq!(&raw[..6], b"header");
    assert!(raw[6..].iter().all(|&b| b == 0));
}
