//! `FilterPolicy` 与 64B Cache-line `BlockedBloomFilterPolicy`.

/// SSTable 点查过滤器策略接口.
pub trait FilterPolicy: Send + Sync {
    /// 返回用于 MetaIndex 命名 (`"filter.<name>"`) 的稳定策略标识.
    fn name(&self) -> &str;

    /// 根据一批去重有序 `user_key` 生成序列化过滤器载荷.
    fn create_filter(&self, user_keys: &[&[u8]]) -> Vec<u8>;

    /// 判断 `user_key` 是否可能存在于 `filter` 中 (`false` 表示必不存在).
    fn key_may_match(&self, user_key: &[u8], filter: &[u8]) -> bool;

    /// 流式哈希计算 (支持时 `SSTableBuilder` 零拷贝仅缓存 `(h1, h2)` 哈希对).
    fn hash_key_for_filter(&self, _user_key: &[u8]) -> Option<(u64, u64)> {
        None
    }

    /// 基于预计算哈希对生成过滤器载荷.
    fn create_filter_from_hashes(&self, _hashes: &[(u64, u64)]) -> Option<Vec<u8>> {
        None
    }
}

/// 64B (512-bit) Cache-line 对齐分块布隆过滤器, 全部探测位均落在单个缓存行内.
#[derive(Debug, Clone)]
pub struct BlockedBloomFilterPolicy {
    bits_per_key: usize,
    num_probes: usize,
}

impl Default for BlockedBloomFilterPolicy {
    fn default() -> Self {
        Self::new(10)
    }
}

impl BlockedBloomFilterPolicy {
    /// 按每个键目标比特数构造策略 (推荐 `10`, 对应约 `1%` 假阳性率).
    pub fn new(bits_per_key: usize) -> Self {
        let bits = bits_per_key.max(2);
        let probes = (((bits as f64) * 0.69).round() as usize).clamp(1, 30);
        Self {
            bits_per_key: bits,
            num_probes: probes,
        }
    }
}

impl FilterPolicy for BlockedBloomFilterPolicy {
    fn name(&self) -> &str {
        "aidb.BlockedBloom"
    }

    fn create_filter(&self, user_keys: &[&[u8]]) -> Vec<u8> {
        build_blocked_filter_iter(
            user_keys.len(),
            self.bits_per_key,
            self.num_probes,
            user_keys.iter().map(|k| bloom_double_hash(k)),
            |h1, n| (h1 as usize) % n,
        )
    }

    fn hash_key_for_filter(&self, user_key: &[u8]) -> Option<(u64, u64)> {
        Some(bloom_double_hash(user_key))
    }

    fn create_filter_from_hashes(&self, hashes: &[(u64, u64)]) -> Option<Vec<u8>> {
        Some(build_blocked_filter_iter(
            hashes.len(),
            self.bits_per_key,
            self.num_probes,
            hashes.iter().copied(),
            |h1, n| (h1 as usize) % n,
        ))
    }

    fn key_may_match(&self, user_key: &[u8], filter: &[u8]) -> bool {
        if filter.len() < 65 {
            return true;
        }
        let body_len = filter.len() - 1;
        if !body_len.is_multiple_of(64) {
            return true;
        }
        let num_probes = filter[body_len] as usize;
        if num_probes == 0 || num_probes > 30 {
            return true;
        }
        let num_blocks = body_len / 64;
        let (h1, h2) = bloom_double_hash(user_key);
        let block_idx = (h1 as usize) % num_blocks;
        let block_offset = block_idx * 64;
        let mut h = h2;
        for _ in 0..num_probes {
            let bit_pos = (h as usize) & 511;
            if (filter[block_offset + (bit_pos >> 3)] & (1u8 << (bit_pos & 7))) == 0 {
                return false;
            }
            h = h.wrapping_add(h1).rotate_left(13);
        }
        true
    }
}

#[inline]
fn bloom_double_hash(data: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x9e37_79b9_7f4a_7c15;
    for &b in data {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2
            .wrapping_add(u64::from(b))
            .wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h2 ^= h2 >> 30;
    }
    h1 ^= h1 >> 33;
    h1 = h1.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h1 ^= h1 >> 33;
    (h1, h2 | 1)
}

/// 8B 字级双哈希 + `fastrange` 64B Cache-line 分块布隆过滤器 (`"aidb.BlockedBloom2"`).
#[derive(Debug, Clone)]
pub struct BlockedBloom2FilterPolicy {
    bits_per_key: usize,
    num_probes: usize,
}

impl Default for BlockedBloom2FilterPolicy {
    fn default() -> Self {
        Self::new(10)
    }
}

impl BlockedBloom2FilterPolicy {
    /// 按每个键目标比特数构造策略 (推荐 `10`, 对应约 `1%` 假阳性率).
    pub fn new(bits_per_key: usize) -> Self {
        let bits = bits_per_key.max(2);
        let probes = (((bits as f64) * 0.69).round() as usize).clamp(1, 30);
        Self {
            bits_per_key: bits,
            num_probes: probes,
        }
    }

    /// 按目标假阳性率换算 `bits_per_key` 构造策略 (`0.01` 对应 `10` bits/key).
    pub fn from_false_positive_rate(fpr: f64) -> Self {
        let clamped = fpr.clamp(1e-9, 0.5);
        let ln2_sq = std::f64::consts::LN_2 * std::f64::consts::LN_2;
        let bits = ((-clamped.ln()) / ln2_sq).round().clamp(2.0, 64.0) as usize;
        Self::new(bits)
    }
}

#[inline]
fn bloom2_double_hash(data: &[u8]) -> (u64, u64) {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xbf58_476d_1ce4_e5b9;
    let mut h1 = (data.len() as u64).wrapping_mul(K1) ^ 0x94d0_49bb_1331_11eb;
    let mut h2 = (data.len() as u64).wrapping_mul(K2) ^ 0x517c_c1b7_2722_0a95;
    let (chunks, rem) = data.as_chunks::<8>();
    for &c in chunks {
        let w = u64::from_le_bytes(c);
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

#[inline]
fn fastrange(hash: u64, n: usize) -> usize {
    ((u128::from(hash) * (n as u128)) >> 64) as usize
}

fn build_blocked_filter_iter(
    count: usize,
    bits_per_key: usize,
    num_probes: usize,
    hashes: impl Iterator<Item = (u64, u64)>,
    block_index: fn(u64, usize) -> usize,
) -> Vec<u8> {
    let total_bits = (count * bits_per_key).max(512);
    let num_blocks = total_bits.div_ceil(512);
    let total_bytes = num_blocks * 64;
    let mut buf = vec![0u8; total_bytes + 1];
    buf[total_bytes] = num_probes as u8;

    for (h1, h2) in hashes {
        let block_offset = block_index(h1, num_blocks) * 64;
        let mut h = h2;
        for _ in 0..num_probes {
            let bit_pos = (h as usize) & 511;
            buf[block_offset + (bit_pos >> 3)] |= 1u8 << (bit_pos & 7);
            h = h.wrapping_add(h1).rotate_left(13);
        }
    }
    buf
}

impl FilterPolicy for BlockedBloom2FilterPolicy {
    fn name(&self) -> &str {
        "aidb.BlockedBloom2"
    }

    fn create_filter(&self, user_keys: &[&[u8]]) -> Vec<u8> {
        build_blocked_filter_iter(
            user_keys.len(),
            self.bits_per_key,
            self.num_probes,
            user_keys.iter().map(|k| bloom2_double_hash(k)),
            fastrange,
        )
    }

    fn hash_key_for_filter(&self, user_key: &[u8]) -> Option<(u64, u64)> {
        Some(bloom2_double_hash(user_key))
    }

    fn create_filter_from_hashes(&self, hashes: &[(u64, u64)]) -> Option<Vec<u8>> {
        Some(build_blocked_filter_iter(
            hashes.len(),
            self.bits_per_key,
            self.num_probes,
            hashes.iter().copied(),
            fastrange,
        ))
    }

    fn key_may_match(&self, user_key: &[u8], filter: &[u8]) -> bool {
        if filter.len() < 65 {
            return true;
        }
        let body_len = filter.len() - 1;
        if !body_len.is_multiple_of(64) {
            return true;
        }
        let num_probes = filter[body_len] as usize;
        if num_probes == 0 || num_probes > 30 {
            return true;
        }
        let num_blocks = body_len / 64;
        let (h1, h2) = bloom2_double_hash(user_key);
        let block_idx = fastrange(h1, num_blocks);
        let block_offset = block_idx * 64;
        let mut h = h2;
        for _ in 0..num_probes {
            let bit_pos = (h as usize) & 511;
            if (filter[block_offset + (bit_pos >> 3)] & (1u8 << (bit_pos & 7))) == 0 {
                return false;
            }
            h = h.wrapping_add(h1).rotate_left(13);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_bloom_filter_zero_false_negative_and_fpr() {
        let policy = BlockedBloomFilterPolicy::new(10);
        let keys: Vec<Vec<u8>> = (0..10_000u32)
            .map(|i| format!("key-{i:08}").into_bytes())
            .collect();
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let filter = policy.create_filter(&key_refs);

        for k in &keys {
            assert!(policy.key_may_match(k, &filter));
        }

        let mut fp = 0usize;
        let probes = 10_000u32;
        for i in 10_000..(10_000 + probes) {
            let miss = format!("miss-{i:08}").into_bytes();
            if policy.key_may_match(&miss, &filter) {
                fp += 1;
            }
        }
        let fpr = (fp as f64) / (probes as f64);
        assert!(fpr < 0.02, "unexpected high FPR: {fpr:.4}");
    }

    #[test]
    fn blocked_bloom2_zero_false_negative_and_fpr() {
        let policy = BlockedBloom2FilterPolicy::new(10);
        let keys: Vec<Vec<u8>> = (0..10_000u32)
            .map(|i| format!("key2-{i:08}").into_bytes())
            .collect();
        let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let filter = policy.create_filter(&key_refs);

        for k in &keys {
            assert!(policy.key_may_match(k, &filter));
        }

        let mut fp = 0usize;
        let probes = 10_000u32;
        for i in 10_000..(10_000 + probes) {
            let miss = format!("miss2-{i:08}").into_bytes();
            if policy.key_may_match(&miss, &filter) {
                fp += 1;
            }
        }
        let fpr = (fp as f64) / (probes as f64);
        assert!(fpr < 0.02, "unexpected high Bloom2 FPR: {fpr:.4}");
    }

    #[test]
    fn streaming_hash_filter_matches_batch_filter_byte_for_byte() {
        let keys: Vec<Vec<u8>> = (0..500u32)
            .map(|i| format!("stream_k_{i:06}").into_bytes())
            .collect();
        let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();

        for policy in [
            Box::new(BlockedBloomFilterPolicy::new(10)) as Box<dyn FilterPolicy>,
            Box::new(BlockedBloom2FilterPolicy::new(10)),
        ] {
            let direct = policy.create_filter(&refs);
            let hashes: Vec<(u64, u64)> = refs
                .iter()
                .map(|k| policy.hash_key_for_filter(k).expect("hash"))
                .collect();
            let streamed = policy.create_filter_from_hashes(&hashes).expect("streamed");
            assert_eq!(streamed, direct);
        }
    }
}
