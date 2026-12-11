use super::*;
use crate::common::Error;
use std::thread;

fn key(ns: u64, file: u64, off: u64) -> CacheKey {
    CacheKey {
        namespace_id: ns,
        file_number: file,
        block_offset: off,
    }
}

#[test]
fn config_validation_and_zero_capacity() {
    let bad = BlockCacheConfig {
        num_shards: 3,
        ..Default::default()
    };
    assert!(matches!(
        BlockCache::new(bad, None),
        Err(Error::InvalidArgument(_))
    ));

    let bad_hp = BlockCacheConfig {
        high_pri_pool_ratio: 1.0,
        ..Default::default()
    };
    assert!(matches!(
        BlockCache::new(bad_hp, None),
        Err(Error::InvalidArgument(_))
    ));

    let zero = BlockCache::with_capacity(0, None);
    let k = key(1, 1, 0);
    zero.insert(k, Bytes::from_static(b"abc"), BlockPriority::Data);
    assert!(zero.get(&k, BlockPriority::Data).is_none());
    let guard = zero.insert_pinned(k, Bytes::from_static(b"xyz"), BlockPriority::High);
    assert_eq!(&*guard, b"xyz");
    assert_eq!(zero.usage_bytes(), 0);
}

#[test]
fn namespace_isolation_overwrite_and_oversized_block() {
    let cfg = BlockCacheConfig {
        capacity: 256,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let cache = BlockCache::new(cfg, None).unwrap();
    let ns1 = cache.new_namespace_id();
    let ns2 = cache.new_namespace_id();
    assert_ne!(ns1, ns2);

    cache.insert(
        key(ns1, 1, 0),
        Bytes::from(vec![1u8; 64]),
        BlockPriority::Data,
    );
    cache.insert(
        key(ns2, 1, 0),
        Bytes::from(vec![2u8; 64]),
        BlockPriority::Data,
    );
    assert_eq!(
        cache.get(&key(ns1, 1, 0), BlockPriority::Data).unwrap()[0],
        1
    );
    assert_eq!(
        cache.get(&key(ns2, 1, 0), BlockPriority::Data).unwrap()[0],
        2
    );

    // 覆盖更新
    cache.insert(
        key(ns1, 1, 0),
        Bytes::from(vec![9u8; 32]),
        BlockPriority::Data,
    );
    assert_eq!(cache.usage_bytes(), 96);

    // 插入超过 shard_cap 的超大块应跳过且不破坏现有缓存
    cache.insert(
        key(ns1, 2, 0),
        Bytes::from(vec![3u8; 512]),
        BlockPriority::Data,
    );
    assert_eq!(
        cache.get(&key(ns1, 1, 0), BlockPriority::Data).unwrap()[0],
        9
    );
    assert!(cache.erase(&key(ns1, 1, 0)));
    assert_eq!(cache.usage_bytes(), 64);
}

#[test]
fn scan_resistance_protects_high_pri_and_hot_data() {
    let cfg = BlockCacheConfig {
        capacity: 1024,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let stats = Arc::new(Statistics::new());
    let cache = BlockCache::new(cfg, Some(Arc::clone(&stats))).unwrap();

    let hp_key = key(1, 1, 0);
    let hot_key = key(1, 2, 0);
    cache.insert(hp_key, Bytes::from(vec![7u8; 128]), BlockPriority::High);
    cache.insert(hot_key, Bytes::from(vec![8u8; 128]), BlockPriority::Data);
    // 二次命中将 hot_key 从 cold_data 晋升至 hot_data
    assert!(cache.get(&hot_key, BlockPriority::Data).is_some());

    // 连续注入 10x 容量的一次性范围扫描块
    for i in 0..80u64 {
        cache.insert(
            key(1, 100, i * 128),
            Bytes::from(vec![1u8; 128]),
            BlockPriority::Data,
        );
    }

    assert!(cache.get(&hp_key, BlockPriority::High).is_some());
    assert!(cache.get(&hot_key, BlockPriority::Data).is_some());
    let snap = stats.snapshot();
    assert!(snap.block_cache_high_pri_hits >= 1);
    assert!(snap.block_cache_data_hits >= 2);
    assert!(snap.block_cache_evictions > 0);

    let sharded = BlockCache::new(
        BlockCacheConfig {
            capacity: 1024,
            num_shards: 4,
            high_pri_pool_ratio: 0.5,
            hot_data_ratio: 0.5,
        },
        None,
    )
    .unwrap();
    let _pg = sharded.insert_pinned(
        key(1, 9, 0),
        Bytes::from(vec![3u8; 320]),
        BlockPriority::High,
    );
    assert!(sharded.get(&key(1, 9, 0), BlockPriority::High).is_some());
    sharded.insert(
        key(1, 9, 1),
        Bytes::from(vec![4u8; 320]),
        BlockPriority::Data,
    );
    assert!(sharded.get(&key(1, 9, 1), BlockPriority::Data).is_none());
}

#[test]
fn pin_guard_prevents_eviction_and_evicts_on_drop() {
    let cfg = BlockCacheConfig {
        capacity: 256,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let cache = BlockCache::new(cfg, None).unwrap();
    let pinned_key = key(1, 1, 0);
    let guard = cache.insert_pinned(pinned_key, Bytes::from(vec![5u8; 200]), BlockPriority::High);

    // 再插入 200B, 因 pinned_key 被钉住暂时允许超额保留
    cache.insert(
        key(1, 2, 0),
        Bytes::from(vec![6u8; 200]),
        BlockPriority::Data,
    );
    assert!(cache.get(&pinned_key, BlockPriority::High).is_some());

    drop(guard);
    assert!(cache.usage_bytes() <= 256);
}

#[test]
fn concurrent_mixed_access_respects_capacity() {
    let cfg = BlockCacheConfig {
        capacity: 16 * 1024,
        num_shards: 16,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let cache = BlockCache::new(cfg, None).unwrap();
    let handles: Vec<_> = (0..8u64)
        .map(|t| {
            let c = Arc::clone(&cache);
            thread::spawn(move || {
                for i in 0..200u64 {
                    let k = key(1, t, (i % 50) * 64);
                    if i % 4 == 0 {
                        let g =
                            c.insert_pinned(k, Bytes::from(vec![1u8; 128]), BlockPriority::High);
                        assert_eq!(g.len(), 128);
                    } else {
                        c.insert(k, Bytes::from(vec![2u8; 128]), BlockPriority::Data);
                        let _ = c.get(&k, BlockPriority::Data);
                    }
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }
    assert!(cache.usage_bytes() <= cache.capacity());
}

#[test]
fn block_cache_concurrent_parsed_hits_and_second_chance_eviction() {
    let cfg = BlockCacheConfig {
        capacity: 512,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let stats = Arc::new(Statistics::new());
    let cache = BlockCache::new(cfg, Some(Arc::clone(&stats))).unwrap();

    // 插入 4 个 128B 块 (共 512B), 分别晋升 hot 并读热点 k0
    let k0 = key(1, 1, 0);
    cache.insert_parsed(
        k0,
        Bytes::from(vec![1u8; 128]),
        Arc::new(10u64),
        BlockPriority::Data,
    );
    assert!(cache.get_parsed::<u64>(&k0, BlockPriority::Data).is_ok());

    // 4 线程并发只读命中 k0 (各 500 次), 校验分片统计求和精确
    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&cache);
        handles.push(thread::spawn(move || {
            for _ in 0..500 {
                let v = c.get_parsed::<u64>(&k0, BlockPriority::Data).unwrap();
                assert_eq!(*v, 10);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let cs = cache.stats();
    assert_eq!(cs.hits, 2001);
    assert_eq!(cs.lookups, 2001);
    assert_eq!(stats.snapshot().block_cache_data_hits, 2001);

    // 注入新块触发淘汰时, k0 因 Second-Chance 仍应存活或优先保护热点
    for i in 1..=6u64 {
        cache.insert(
            key(1, 2, i * 128),
            Bytes::from(vec![2u8; 128]),
            BlockPriority::Data,
        );
    }
    assert!(cache.get_parsed::<u64>(&k0, BlockPriority::Data).is_ok());
}

#[test]
fn block_cache_with_parsed_borrows_hot_entry_and_promotes_cold() {
    let cfg = BlockCacheConfig {
        capacity: 1024,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let cache = BlockCache::new(cfg, None).unwrap();
    let k_data = key(1, 1, 0);
    let k_raw = key(1, 1, 128);
    let k_miss = key(1, 1, 256);

    cache.insert_parsed(
        k_data,
        Bytes::from(vec![1u8; 64]),
        Arc::new(42u64),
        BlockPriority::Data,
    );
    cache.insert(k_raw, Bytes::from(vec![2u8; 64]), BlockPriority::Data);

    // 1. 冷块晋升热段并通过闭包借用
    let v1 = cache
        .with_parsed::<u64, _>(&k_data, BlockPriority::Data, |v| *v + 1)
        .unwrap();
    assert_eq!(v1, 43);

    // 2. 热块并发读借用命中
    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&cache);
        handles.push(thread::spawn(move || {
            for _ in 0..200 {
                let res = c
                    .with_parsed::<u64, _>(&k_data, BlockPriority::Data, |v| *v * 2)
                    .unwrap();
                assert_eq!(res, 84);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // 3. 未命中与类型不匹配回退
    assert!(matches!(
        cache.with_parsed::<u64, _>(&k_miss, BlockPriority::Data, |v| *v),
        Err(None)
    ));
    assert!(matches!(
        cache.with_parsed::<u64, _>(&k_raw, BlockPriority::Data, |v| *v),
        Err(Some(_))
    ));
    assert!(matches!(
        cache.with_parsed::<String, _>(&k_data, BlockPriority::Data, |s| s.len()),
        Err(Some(_))
    ));
}

#[test]
fn with_parsed_zero_capacity_records_lookup_and_miss_and_get_hits_parsed_hot() {
    let stats = Arc::new(Statistics::new());
    let zero = BlockCache::with_capacity(0, Some(Arc::clone(&stats)));
    let k = key(1, 1, 0);
    assert!(matches!(
        zero.with_parsed::<u64, _>(&k, BlockPriority::Data, |v| *v),
        Err(None)
    ));
    let cs = zero.stats();
    assert_eq!(cs.lookups, 1);
    assert_eq!(cs.misses, 1);
    assert_eq!(stats.snapshot().block_cache_data_misses, 1);

    let cfg = BlockCacheConfig {
        capacity: 1024,
        num_shards: 1,
        high_pri_pool_ratio: 0.25,
        hot_data_ratio: 0.5,
    };
    let cache = BlockCache::new(cfg, None).unwrap();
    cache.insert_parsed(
        k,
        Bytes::from_static(b"raw-block"),
        Arc::new(99u64),
        BlockPriority::Data,
    );
    // 晋升至热段后 get() 仍能直接命中原始 Bytes
    assert!(
        cache
            .with_parsed::<u64, _>(&k, BlockPriority::Data, |v| *v)
            .is_ok()
    );
    assert_eq!(
        cache.get(&k, BlockPriority::Data).as_deref(),
        Some(b"raw-block".as_slice())
    );
}
