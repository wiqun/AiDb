//! `BlockCache` 公开配置, 优先级, 键与统计快照类型.

use crate::common::{Error, Result};

/// `BlockCache` 查找键.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub namespace_id: u64,
    pub file_number: u64,
    pub block_offset: u64,
}

/// 缓存块优先级.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockPriority {
    /// Index / Filter / RangeDel 等高频结构化元块.
    High,
    /// 普通 Data Block.
    Data,
}

/// `BlockCache` 配置.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockCacheConfig {
    pub capacity: usize,
    pub num_shards: usize,
    pub high_pri_pool_ratio: f64,
    pub hot_data_ratio: f64,
}

impl Default for BlockCacheConfig {
    fn default() -> Self {
        Self {
            capacity: 64 * 1024 * 1024,
            num_shards: 64,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.50,
        }
    }
}

impl BlockCacheConfig {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.num_shards == 0 || !self.num_shards.is_power_of_two() {
            return Err(Error::InvalidArgument(
                "num_shards must be a non-zero power of two".into(),
            ));
        }
        let hp = self.high_pri_pool_ratio;
        if hp.is_nan() || !(0.0..1.0).contains(&hp) {
            return Err(Error::InvalidArgument(
                "high_pri_pool_ratio must be in [0.0, 1.0)".into(),
            ));
        }
        let hot = self.hot_data_ratio;
        if hot.is_nan() || !(0.0..=1.0).contains(&hot) {
            return Err(Error::InvalidArgument(
                "hot_data_ratio must be in [0.0, 1.0]".into(),
            ));
        }
        Ok(())
    }
}

/// 缓存统计快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub lookups: u64,
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
}

impl CacheStats {
    pub fn hit_rate(&self) -> f64 {
        if self.lookups == 0 {
            0.0
        } else {
            self.hits as f64 / self.lookups as f64
        }
    }
}
