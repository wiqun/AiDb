use super::*;
use crate::common::{ValueType, encode_internal_key};

#[test]
fn data_block_prefix_compression_and_seek() {
    let mut entries = Vec::new();
    for i in 0..64u32 {
        let k = encode_internal_key(
            format!("user:prefix:{i:04}").as_bytes(),
            100 - u64::from(i),
            ValueType::Put,
        );
        let v = format!("val-{i}").into_bytes();
        entries.push((k, v));
    }

    for interval in [4usize, 16usize] {
        let mut builder = BlockBuilder::new(interval, false);
        for (k, v) in &entries {
            builder.add(k, v);
        }
        let block = Block::from_bytes(Bytes::from(builder.finish())).expect("parse block");
        let mut iter = block.iter(true, None);

        iter.seek_to_first();
        for (k, v) in &entries {
            assert!(iter.valid());
            assert_eq!(iter.key(), k.as_slice());
            assert_eq!(iter.value(), v.as_slice());
            iter.next();
        }
        assert!(!iter.valid());

        iter.seek_to_last();
        for (k, v) in entries.iter().rev() {
            assert!(iter.valid());
            assert_eq!(iter.key(), k.as_slice());
            assert_eq!(iter.value(), v.as_slice());
            iter.prev();
        }
        assert!(!iter.valid());

        let target = encode_internal_key(b"user:prefix:0025", 999, ValueType::Put);
        iter.seek(&target);
        assert!(iter.valid());
        assert_eq!(iter.key(), entries[25].0.as_slice());
        assert!(iter.status().is_ok());
    }
}

#[test]
fn data_block_hash_index_multi_version_and_collision() {
    // 1. 同一 user_key 多版本跨 restart
    let mut builder = BlockBuilder::new(2, true);
    let mut entries = Vec::new();
    for seq in (1..=6u64).rev() {
        let k = encode_internal_key(b"hot-key", seq, ValueType::Put);
        let v = format!("v-{seq}").into_bytes();
        builder.add(&k, &v);
        entries.push((k, v));
    }
    let extra = encode_internal_key(b"next-key", 1, ValueType::Put);
    builder.add(&extra, b"extra");
    entries.push((extra, b"extra".to_vec()));

    let block = Block::from_bytes(Bytes::from(builder.finish())).expect("parse hash block");
    assert!(block.hash_index.is_some());
    assert!(!block.hash_may_contain_user_key(b"absent-key"));
    assert!(block.hash_may_contain_user_key(b"hot-key"));

    let mut iter = block.iter(true, None);
    let target_v2 = encode_internal_key(b"hot-key", 2, ValueType::Put);
    iter.seek(&target_v2);
    assert!(iter.valid());
    assert_eq!(iter.key(), entries[4].0.as_slice());
    assert_eq!(iter.value(), b"v-2");

    // 2. 超过 253 个 restarts 自动禁用 Hash Index
    let mut big = BlockBuilder::new(1, true);
    for i in 0..300u32 {
        let k = encode_internal_key(format!("k-{i:04}").as_bytes(), 1, ValueType::Put);
        big.add(&k, b"v");
    }
    let big_block = Block::from_bytes(Bytes::from(big.finish())).expect("parse big block");
    assert!(big_block.hash_index.is_none());
    assert_eq!(big_block.num_restarts(), 300);
    let mut big_iter = big_block.iter(true, None);
    let t = encode_internal_key(b"k-0280", 1, ValueType::Put);
    big_iter.seek(&t);
    assert!(big_iter.valid());
    assert_eq!(extract_user_key(big_iter.key()), b"k-0280");
}

#[test]
fn shortest_separator_preserves_order() {
    let a = encode_internal_key(b"abcdef", 10, ValueType::Put);
    let b = encode_internal_key(b"abczzz", 5, ValueType::Put);
    let sep = find_shortest_separator(&a, &b);
    assert!(compare_internal_key(&a, &sep) != Ordering::Greater);
    assert!(compare_internal_key(&sep, &b) == Ordering::Less);
    assert!(extract_user_key(&sep).len() < extract_user_key(&a).len());

    let succ = find_short_successor(&a);
    assert!(compare_internal_key(&a, &succ) == Ordering::Less);
}

#[test]
fn find_index_handle_parts_and_seek_parts_match_legacy_across_boundaries() {
    use crate::sstable::format::BlockHandle;

    let packed_put = |seq: u64| (!(seq << 8) & !0xff) | u64::from(ValueType::Put as u8);

    // 1. IndexBlock (restart_interval = 1 与 4): < first, exact, gap, > last
    for interval in [1usize, 4usize] {
        let mut idx_builder = BlockBuilder::new(interval, false);
        let mut handles = Vec::new();
        for i in 0..16u64 {
            let k = encode_internal_key(format!("idx_{:03}", i * 10).as_bytes(), 1, ValueType::Put);
            let h = BlockHandle::new(i * 4096, 1024 + i);
            let mut hbuf = Vec::new();
            h.encode_to(&mut hbuf);
            idx_builder.add(&k, &hbuf);
            handles.push(h);
        }
        let idx_block =
            Block::from_bytes_with_restart_interval(Bytes::from(idx_builder.finish()), interval)
                .expect("idx");
        let probes = [
            b"idx_000".to_vec(),
            b"idx_005".to_vec(),
            b"idx_050".to_vec(),
            b"idx_150".to_vec(),
            b"idx_999".to_vec(),
        ];
        for p in &probes {
            let raw_t = encode_internal_key(p, 100, ValueType::Put);
            let mut it = idx_block.iter(true, None);
            it.seek(&raw_t);
            let legacy = if it.valid() {
                Some(BlockHandle::decode_from(it.value()).unwrap().0)
            } else {
                None
            };
            let fast = idx_block
                .find_index_handle_parts(p, packed_put(100))
                .expect("fast idx");
            assert_eq!(fast, legacy, "mismatch for {:?} interval={interval}", p);
        }
    }

    // 2. DataBlock Hash Index (Empty / Restart / Collision) + global_seqno
    let mut data_builder = BlockBuilder::new(2, true);
    for i in 0..8u32 {
        let k = encode_internal_key(format!("dk_{i:02}").as_bytes(), 0, ValueType::Put);
        let v = format!("dv_{i:02}").into_bytes();
        data_builder.add(&k, &v);
    }
    let data_block = Block::from_bytes(Bytes::from(data_builder.finish())).expect("data");

    let empty_key = (0..1000u32)
        .map(|i| format!("absent_probe_{i}").into_bytes())
        .find(|k| data_block.probe_hash_restart(k) == HashProbe::Empty)
        .expect("empty bucket key");
    assert!(
        data_block
            .seek_internal_point_parts(&empty_key, packed_put(100), Some(42), |_, v| Ok(v))
            .expect("absent")
            .is_none()
    );
    let hit = data_block
        .seek_internal_point_parts(b"dk_05", packed_put(50), Some(42), |k, v| {
            Ok((extract_sequence(k)?, v))
        })
        .expect("hit")
        .expect("some");
    assert_eq!(hit.0, 42);
    assert_eq!(hit.1.as_ref(), b"dv_05");
}

#[test]
fn block_iterator_lazy_restart_index_prev_after_long_forward_scan() {
    let mut builder = BlockBuilder::new(16, true);
    let mut expected = Vec::new();
    for i in 0..140u32 {
        let k = encode_internal_key(format!("lk_{i:04}").as_bytes(), 10, ValueType::Put);
        let v = format!("lv_{i:04}").into_bytes();
        builder.add(&k, &v);
        expected.push((k, v));
    }
    let block = Block::from_bytes(Bytes::from(builder.finish())).expect("block");
    assert!(block.num_restarts() >= 8);

    let mut it = block.iter(true, None);
    it.seek_to_first();
    for _ in 0..95 {
        assert!(it.valid());
        it.next();
    }
    assert_eq!(it.key(), expected[95].0.as_slice());

    // 在段首 (96 = 6 * 16), 段中, 段尾附近来回 prev/next
    it.next();
    assert_eq!(it.key(), expected[96].0.as_slice());
    it.prev();
    assert_eq!(it.key(), expected[95].0.as_slice());
    it.prev();
    assert_eq!(it.key(), expected[94].0.as_slice());

    it.seek_to_last();
    let mut rev = Vec::new();
    while it.valid() {
        rev.push((it.key().to_vec(), it.value().to_vec()));
        it.prev();
    }
    rev.reverse();
    assert_eq!(rev, expected);
}
