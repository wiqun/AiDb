//! `FilterPolicy` 与 64B Cache-line `BlockedBloomFilterPolicy`.

/// SSTable 点查过滤器策略接口.
pub trait FilterPolicy: Send + Sync {
    /// 返回用于 MetaIndex 命名 (`"filter.<name>"`) 的稳定策略标识.
    fn name(&self) -> &str;

    /// 根据一批去重有序 `user_key` 生成序列化过滤器载荷.
    fn create_filter(&self, user_keys: &[&[u8]]) -> Vec<u8>;

    /// 判断 `user_key` 是否可能存在于 `filter` 中 (`false` 表示必不存在).
    fn key_may_match(&self, user_key: &[u8], filter: &[u8]) -> bool;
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
        let total_bits = (user_keys.len() * self.bits_per_key).max(512);
        let num_blocks = total_bits.div_ceil(512);
        let total_bytes = num_blocks * 64;
        let mut buf = vec![0u8; total_bytes + 1];
        buf[total_bytes] = self.num_probes as u8;

        for &key in user_keys {
            let (h1, h2) = bloom_double_hash(key);
            let block_idx = (h1 as usize) % num_blocks;
            let block_offset = block_idx * 64;
            let mut h = h2;
            for _ in 0..self.num_probes {
                let bit_pos = (h as usize) & 511;
                buf[block_offset + (bit_pos >> 3)] |= 1u8 << (bit_pos & 7);
                h = h.wrapping_add(h1).rotate_left(13);
            }
        }
        buf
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
}
