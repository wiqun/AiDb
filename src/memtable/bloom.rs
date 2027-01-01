//! 按 CF 可配的轻量 Whole-Key `MemTable` Bloom (`AtomicU64` 单字分块, 所有探测位落在单个缓存行).

use std::sync::atomic::{AtomicU64, Ordering};

/// 每个键在单个 `u64` 字内的探测位数.
const NUM_PROBES: u32 = 5;

/// 固定大小、按需惰性分配的 `AtomicU64` Whole-Key Bloom.
pub(crate) struct MemTableBloom {
    words: Box<[AtomicU64]>,
}

impl MemTableBloom {
    pub(crate) fn new(num_words: usize) -> Self {
        let len = num_words.max(1);
        let words: Vec<AtomicU64> = (0..len).map(|_| AtomicU64::new(0)).collect();
        Self {
            words: words.into_boxed_slice(),
        }
    }

    /// 返回 Bloom 位图实际堆内存字节数.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.words.len() * std::mem::size_of::<AtomicU64>()
    }

    #[inline]
    fn locate(&self, key: &[u8]) -> Option<(&AtomicU64, u64)> {
        let (h1, h2) = bloom_hash(key);
        let word_idx = fastrange(h1, self.words.len());
        let mut h = h2;
        let mut mask = 0u64;
        for _ in 0..NUM_PROBES {
            mask |= 1u64 << ((h & 63) as u32);
            h = h.wrapping_add(h1).rotate_left(13);
        }
        self.words.get(word_idx).map(|word| (word, mask))
    }

    /// 写入键的探测位 (`Release` 发布位图, 调用方必须先于有序索引插入调用).
    #[inline]
    pub(crate) fn insert(&self, key: &[u8]) {
        if let Some((word, mask)) = self.locate(key) {
            word.fetch_or(mask, Ordering::Release);
        }
    }

    /// 查询键是否可能存在 (`false` 表示必不在本表点操作集合中, 无假阴性).
    #[inline]
    pub(crate) fn may_contain(&self, key: &[u8]) -> bool {
        match self.locate(key) {
            Some((word, mask)) => word.load(Ordering::Acquire) & mask == mask,
            None => true,
        }
    }
}

#[inline]
fn fastrange(hash: u64, n: usize) -> usize {
    ((u128::from(hash) * (n as u128)) >> 64) as usize
}

#[inline]
fn bloom_hash(data: &[u8]) -> (u64, u64) {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    let mut h1 = (data.len() as u64).wrapping_mul(K1) ^ 0x94d0_49bb_1331_11eb;
    let mut h2 = (data.len() as u64).wrapping_mul(K2) ^ 0x517c_c1b7_2722_0a95;
    let (chunks, rem) = data.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_le_bytes(chunk);
        h1 = (h1 ^ w).wrapping_mul(K1).rotate_left(27);
        h2 = h2.wrapping_add(w).wrapping_mul(K2).rotate_left(31);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= u64::from(b) << (i * 8);
        }
        h1 = (h1 ^ tail).wrapping_mul(K1);
        h2 = h2.wrapping_add(tail).wrapping_mul(K2);
    }
    h1 ^= h1 >> 33;
    h1 = h1.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h1 ^= h1 >> 33;
    h2 ^= h2 >> 30;
    h2 = h2.wrapping_mul(K2);
    h2 ^= h2 >> 27;
    (h1, h2 | 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bloom_no_false_negatives_and_low_false_positive_rate() {
        let bloom = MemTableBloom::new(1310);
        let keys: Vec<String> = (0..8000).map(|i| format!("key:{i:05}")).collect();
        for key in &keys {
            bloom.insert(key.as_bytes());
        }
        for key in &keys {
            assert!(
                bloom.may_contain(key.as_bytes()),
                "bloom false negative for {key}"
            );
        }

        let mut false_positives = 0usize;
        let misses = 8000usize;
        for i in 0..misses {
            let key = format!("miss:{i:05}");
            if bloom.may_contain(key.as_bytes()) {
                false_positives += 1;
            }
        }
        let rate = false_positives as f64 / misses as f64;
        assert!(rate < 0.05, "bloom false positive rate too high: {rate:.4}");
    }

    #[test]
    fn bloom_empty_and_single_word_collision() {
        let empty = MemTableBloom::new(64);
        let mut false_positives = 0usize;
        for i in 0..1024u32 {
            let key = format!("empty-miss-{i}");
            if empty.may_contain(key.as_bytes()) {
                false_positives += 1;
            }
        }
        assert_eq!(false_positives, 0, "empty bloom must reject missing keys");

        let bloom = MemTableBloom::new(1);
        let k1 = b"collision-key-a";
        let k2 = b"collision-key-b";
        bloom.insert(k1);
        assert!(bloom.may_contain(k1));
        bloom.insert(k2);
        assert!(bloom.may_contain(k1));
        assert!(bloom.may_contain(k2));
        assert_eq!(bloom.memory_bytes(), 8);
    }

    #[test]
    fn bloom_word_index_is_stable_across_keys_of_varied_length() {
        let bloom = MemTableBloom::new(17);
        let keys: [&[u8]; 6] = [
            b"",
            b"a",
            b"abcdefg",
            b"abcdefgh",
            b"abcdefghi",
            b"a-much-longer-key-that-crosses-multiple-eight-byte-chunks",
        ];
        for key in keys {
            bloom.insert(key);
        }
        for key in keys {
            assert!(bloom.may_contain(key));
        }
    }
}
