//! 引擎级与列族级纯配置体系 (`DbOptions`, `ColumnFamilyOptions`, `ReadOptions`, `WriteOptions`).

use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::common::error::{Error, Result};
use crate::common::extensions::{CompactionFilter, CompactionRemovalListener, MergeOperator};

/// 前缀提取器契约, 用于在 `SSTable` 内构建 `PrefixBloom` 加速同前缀范围扫描.
pub trait SliceTransform: Send + Sync {
    /// 提取器稳定名称标识.
    fn name(&self) -> &str;

    /// 从完整 `UserKey` 中切出前缀切片 (须保证切片字典序与前缀区间一致).
    fn transform<'a>(&self, key: &'a [u8]) -> &'a [u8];

    /// 判断 `key` 是否包含可提取的有效前缀.
    fn in_domain(&self, key: &[u8]) -> bool;
}
use crate::common::fs::FileSystem;
use crate::common::statistics::Statistics;

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// `SSTable` 块级压缩算法.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionType {
    #[default]
    None = 0,
    Lz4 = 1,
    Snappy = 2,
    Zstd = 3,
}

impl CompressionType {
    /// 判断当前编译特性是否支持该压缩算法.
    pub fn validate_supported(self) -> Result<()> {
        #[cfg(not(feature = "zstd"))]
        if self == CompressionType::Zstd {
            return Err(Error::InvalidArgument(
                "CompressionType::Zstd requires cargo feature `zstd`".into(),
            ));
        }
        Ok(())
    }
}

/// 数据库实例级运行配置.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DbOptions {
    pub create_if_missing: bool,
    pub error_if_exists: bool,
    pub max_open_files: usize,
    pub use_wal: bool,
    pub max_wal_size: u64,
    pub max_total_wal_size: u64,
    /// 活跃 WAL 文件预分配并零填充的字节数 (`0` 禁用). 启用时实际写入已分配块, 降低 ext4 fdatasync 元数据开销.
    pub wal_preallocate_size: u64,
    pub group_commit_batch_us: u64,
    pub max_manifest_size: usize,
    pub max_background_flushes: usize,
    pub max_background_compactions: usize,
    pub delayed_write_rate_bytes_per_sec: u64,
    pub use_fsync: bool,
    #[serde(skip)]
    pub fs: Option<Arc<dyn FileSystem>>,
    #[serde(skip)]
    pub statistics: Option<Arc<Statistics>>,
}

impl fmt::Debug for DbOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbOptions")
            .field("create_if_missing", &self.create_if_missing)
            .field("error_if_exists", &self.error_if_exists)
            .field("max_open_files", &self.max_open_files)
            .field("use_wal", &self.use_wal)
            .field("max_wal_size", &self.max_wal_size)
            .field("max_total_wal_size", &self.max_total_wal_size)
            .field("wal_preallocate_size", &self.wal_preallocate_size)
            .field("group_commit_batch_us", &self.group_commit_batch_us)
            .field("max_manifest_size", &self.max_manifest_size)
            .field("max_background_flushes", &self.max_background_flushes)
            .field(
                "max_background_compactions",
                &self.max_background_compactions,
            )
            .field(
                "delayed_write_rate_bytes_per_sec",
                &self.delayed_write_rate_bytes_per_sec,
            )
            .field("use_fsync", &self.use_fsync)
            .finish()
    }
}

impl Default for DbOptions {
    fn default() -> Self {
        Self {
            create_if_missing: true,
            error_if_exists: false,
            max_open_files: 1000,
            use_wal: true,
            max_wal_size: (64 * MIB) as u64,
            max_total_wal_size: (512 * MIB) as u64,
            wal_preallocate_size: 0,
            group_commit_batch_us: 0,
            max_manifest_size: 64 * MIB,
            max_background_flushes: 2,
            max_background_compactions: 4,
            delayed_write_rate_bytes_per_sec: (16 * MIB) as u64,
            use_fsync: false,
            fs: None,
            statistics: None,
        }
    }
}

impl DbOptions {
    /// 面向测试的小容量预设.
    pub fn for_testing() -> Self {
        Self {
            max_open_files: 64,
            max_wal_size: (2 * MIB) as u64,
            max_total_wal_size: (8 * MIB) as u64,
            max_manifest_size: MIB,
            max_background_flushes: 1,
            max_background_compactions: 1,
            ..Self::default()
        }
    }

    /// 校验实例配置参数合法性.
    pub fn validate(&self) -> Result<()> {
        if self.max_open_files < 16 {
            return Err(Error::InvalidArgument(
                "max_open_files must be >= 16".into(),
            ));
        }
        if self.max_manifest_size < 64 * KIB {
            return Err(Error::InvalidArgument(
                "max_manifest_size must be >= 64 KiB".into(),
            ));
        }
        if self.max_background_flushes == 0 {
            return Err(Error::InvalidArgument(
                "max_background_flushes must be >= 1".into(),
            ));
        }
        if self.max_background_compactions == 0 {
            return Err(Error::InvalidArgument(
                "max_background_compactions must be >= 1".into(),
            ));
        }
        if self.delayed_write_rate_bytes_per_sec == 0 {
            return Err(Error::InvalidArgument(
                "delayed_write_rate_bytes_per_sec must be > 0".into(),
            ));
        }
        if self.wal_preallocate_size > 0
            && self.max_wal_size > 0
            && self.wal_preallocate_size > self.max_wal_size
        {
            return Err(Error::InvalidArgument(
                "wal_preallocate_size must be <= max_wal_size".into(),
            ));
        }
        Ok(())
    }
}

/// 列族级存储与压实配置.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ColumnFamilyOptions {
    pub write_buffer_size: usize,
    pub max_write_buffer_number: usize,
    pub min_write_buffer_number_to_merge: usize,
    pub block_size: usize,
    pub block_restart_interval: usize,
    pub enable_block_hash_index: bool,
    pub compression: CompressionType,
    pub compression_per_level: Vec<CompressionType>,
    pub bloom_false_positive_rate: f64,
    /// `MemTable` Whole-Key Bloom 位图占 `write_buffer_size` 的字节比例 (`0.0` 禁用, 合法 `(0.0, 0.25]`).
    pub memtable_bloom_ratio: f64,
    pub max_levels: usize,
    pub level0_compaction_trigger: usize,
    pub level0_slowdown_writes_trigger: usize,
    pub level0_stop_writes_trigger: usize,
    pub max_bytes_for_level_base: u64,
    pub max_bytes_for_level_multiplier: u64,
    pub target_file_size_base: u64,
    pub max_compaction_bytes: u64,
    pub level_compaction_dynamic_level_bytes: bool,
    pub subcompaction_min_size: u64,
    pub max_subcompactions: usize,
    pub tombstone_compaction_ratio: f64,
    pub periodic_compaction_secs: u64,
    pub soft_pending_compaction_bytes_limit: u64,
    pub hard_pending_compaction_bytes_limit: u64,
    #[serde(skip)]
    pub merge_operator: Option<Arc<dyn MergeOperator>>,
    #[serde(skip)]
    pub compaction_filter: Option<Arc<dyn CompactionFilter>>,
    #[serde(skip)]
    pub compaction_removal_listener: Option<Arc<dyn CompactionRemovalListener>>,
    #[serde(skip)]
    pub prefix_extractor: Option<Arc<dyn SliceTransform>>,
}

impl fmt::Debug for ColumnFamilyOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColumnFamilyOptions")
            .field("write_buffer_size", &self.write_buffer_size)
            .field("max_write_buffer_number", &self.max_write_buffer_number)
            .field("block_size", &self.block_size)
            .field("compression", &self.compression)
            .field("memtable_bloom_ratio", &self.memtable_bloom_ratio)
            .field("max_levels", &self.max_levels)
            .field("level0_compaction_trigger", &self.level0_compaction_trigger)
            .finish()
    }
}

impl Default for ColumnFamilyOptions {
    fn default() -> Self {
        Self {
            write_buffer_size: 64 * MIB,
            max_write_buffer_number: 4,
            min_write_buffer_number_to_merge: 1,
            block_size: 4 * KIB,
            block_restart_interval: 16,
            enable_block_hash_index: true,
            compression: CompressionType::Lz4,
            compression_per_level: Vec::new(),
            bloom_false_positive_rate: 0.01,
            memtable_bloom_ratio: 0.0,
            max_levels: 7,
            level0_compaction_trigger: 4,
            level0_slowdown_writes_trigger: 8,
            level0_stop_writes_trigger: 16,
            max_bytes_for_level_base: (256 * MIB) as u64,
            max_bytes_for_level_multiplier: 10,
            target_file_size_base: (64 * MIB) as u64,
            max_compaction_bytes: (1600 * MIB) as u64,
            level_compaction_dynamic_level_bytes: true,
            subcompaction_min_size: (64 * MIB) as u64,
            max_subcompactions: 4,
            tombstone_compaction_ratio: 0.25,
            periodic_compaction_secs: 0,
            soft_pending_compaction_bytes_limit: 64 * GIB,
            hard_pending_compaction_bytes_limit: 256 * GIB,
            merge_operator: None,
            compaction_filter: None,
            compaction_removal_listener: None,
            prefix_extractor: None,
        }
    }
}

impl ColumnFamilyOptions {
    /// 面向测试的小容量预设.
    pub fn for_testing() -> Self {
        Self {
            write_buffer_size: MIB,
            max_write_buffer_number: 2,
            block_size: 512,
            compression: CompressionType::None,
            bloom_false_positive_rate: 0.0,
            level0_compaction_trigger: 2,
            level0_slowdown_writes_trigger: 4,
            level0_stop_writes_trigger: 8,
            max_bytes_for_level_base: (10 * MIB) as u64,
            target_file_size_base: (2 * MIB) as u64,
            max_compaction_bytes: (20 * MIB) as u64,
            level_compaction_dynamic_level_bytes: false,
            subcompaction_min_size: 0,
            ..Self::default()
        }
    }

    /// 校验列族配置参数合法性.
    pub fn validate(&self) -> Result<()> {
        self.validate_buffers_and_blocks()?;
        self.validate_compression_and_filter()?;
        self.validate_compaction_limits()?;
        Ok(())
    }

    fn validate_buffers_and_blocks(&self) -> Result<()> {
        if self.write_buffer_size < 64 * KIB {
            return Err(Error::InvalidArgument(
                "write_buffer_size must be >= 64 KiB".into(),
            ));
        }
        if self.max_write_buffer_number < 2 {
            return Err(Error::InvalidArgument(
                "max_write_buffer_number must be >= 2".into(),
            ));
        }
        if self.min_write_buffer_number_to_merge == 0
            || self.min_write_buffer_number_to_merge > self.max_write_buffer_number
        {
            return Err(Error::InvalidArgument(
                "min_write_buffer_number_to_merge must be in 1..=max_write_buffer_number".into(),
            ));
        }
        if self.block_size < 256 {
            return Err(Error::InvalidArgument("block_size must be >= 256".into()));
        }
        if self.block_restart_interval == 0 {
            return Err(Error::InvalidArgument(
                "block_restart_interval must be >= 1".into(),
            ));
        }
        Ok(())
    }

    fn validate_compression_and_filter(&self) -> Result<()> {
        self.compression.validate_supported()?;
        if self.compression_per_level.len() > self.max_levels {
            return Err(Error::InvalidArgument(
                "compression_per_level length exceeds max_levels".into(),
            ));
        }
        for &c in &self.compression_per_level {
            c.validate_supported()?;
        }
        let fp = self.bloom_false_positive_rate;
        if fp.is_nan() || (fp != 0.0 && !(0.0..1.0).contains(&fp)) {
            return Err(Error::InvalidArgument(
                "bloom_false_positive_rate must be 0.0 or in (0.0, 1.0)".into(),
            ));
        }
        let mem_ratio = self.memtable_bloom_ratio;
        if mem_ratio.is_nan() || !(0.0..=0.25).contains(&mem_ratio) {
            return Err(Error::InvalidArgument(
                "memtable_bloom_ratio must be 0.0 or in (0.0, 0.25]".into(),
            ));
        }
        Ok(())
    }

    fn validate_compaction_limits(&self) -> Result<()> {
        if self.max_levels < 2 {
            return Err(Error::InvalidArgument("max_levels must be >= 2".into()));
        }
        if self.level0_compaction_trigger == 0
            || self.level0_slowdown_writes_trigger < self.level0_compaction_trigger
            || self.level0_stop_writes_trigger < self.level0_slowdown_writes_trigger
        {
            return Err(Error::InvalidArgument(
                "invalid level0 trigger ordering (1 <= trigger <= slowdown <= stop)".into(),
            ));
        }
        if self.max_bytes_for_level_base == 0 || self.max_bytes_for_level_multiplier < 2 {
            return Err(Error::InvalidArgument(
                "invalid level base bytes or multiplier (< 2)".into(),
            ));
        }
        if self.target_file_size_base == 0 || self.max_compaction_bytes < self.target_file_size_base
        {
            return Err(Error::InvalidArgument(
                "target_file_size_base must be > 0 and <= max_compaction_bytes".into(),
            ));
        }
        if self.max_subcompactions == 0 {
            return Err(Error::InvalidArgument(
                "max_subcompactions must be >= 1".into(),
            ));
        }
        let ratio = self.tombstone_compaction_ratio;
        if ratio.is_nan() || ratio <= 0.0 || ratio > 1.0 {
            return Err(Error::InvalidArgument(
                "tombstone_compaction_ratio must be in (0.0, 1.0]".into(),
            ));
        }
        if self.soft_pending_compaction_bytes_limit == 0
            || self.hard_pending_compaction_bytes_limit < self.soft_pending_compaction_bytes_limit
        {
            return Err(Error::InvalidArgument(
                "invalid pending compaction bytes limits".into(),
            ));
        }
        Ok(())
    }
}

/// 读请求选项.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOptions {
    pub fill_cache: bool,
    pub verify_checksums: bool,
    pub iterate_lower_bound: Option<Bytes>,
    pub iterate_upper_bound: Option<Bytes>,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            fill_cache: true,
            verify_checksums: true,
            iterate_lower_bound: None,
            iterate_upper_bound: None,
        }
    }
}

/// 写请求选项.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteOptions {
    pub sync: bool,
    pub disable_wal: bool,
    pub no_slowdown: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_for_testing_validate_ok() {
        assert!(DbOptions::default().validate().is_ok());
        assert!(DbOptions::for_testing().validate().is_ok());
        assert!(ColumnFamilyOptions::default().validate().is_ok());
        assert!(ColumnFamilyOptions::for_testing().validate().is_ok());
    }

    #[test]
    fn db_options_rejects_invalid_bounds() {
        let mut opts = DbOptions::for_testing();
        opts.max_open_files = 15;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));

        let mut opts = DbOptions::for_testing();
        opts.max_manifest_size = 1024;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));

        let mut opts = DbOptions::for_testing();
        opts.max_background_flushes = 0;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));

        let mut opts = DbOptions::for_testing();
        opts.max_background_compactions = 0;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));

        let mut opts = DbOptions::for_testing();
        opts.delayed_write_rate_bytes_per_sec = 0;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));

        let mut opts = DbOptions::for_testing();
        opts.wal_preallocate_size = opts.max_wal_size + 1;
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));
        opts.wal_preallocate_size = opts.max_wal_size;
        assert!(opts.validate().is_ok());
    }

    #[test]
    fn cf_options_rejects_invalid_bounds() {
        let mut cf = ColumnFamilyOptions::for_testing();
        cf.write_buffer_size = 1024;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.max_write_buffer_number = 1;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.min_write_buffer_number_to_merge = 10;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.block_size = 128;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.max_levels = 1;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.level0_slowdown_writes_trigger = 1;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.soft_pending_compaction_bytes_limit = cf.hard_pending_compaction_bytes_limit + 1;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        cf.tombstone_compaction_ratio = 0.0;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));
        cf.tombstone_compaction_ratio = 1.1;
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));

        let mut cf = ColumnFamilyOptions::for_testing();
        assert_eq!(cf.memtable_bloom_ratio, 0.0);
        cf.memtable_bloom_ratio = 0.02;
        assert!(cf.validate().is_ok());
        cf.memtable_bloom_ratio = 0.25;
        assert!(cf.validate().is_ok());
        for bad in [-0.01, f64::NAN, 0.26, f64::INFINITY] {
            cf.memtable_bloom_ratio = bad;
            assert!(
                matches!(cf.validate(), Err(Error::InvalidArgument(_))),
                "ratio {bad} must be rejected"
            );
        }
    }

    #[test]
    fn zstd_feature_gate_checked() {
        let mut cf = ColumnFamilyOptions::for_testing();
        cf.compression = CompressionType::Zstd;
        #[cfg(feature = "zstd")]
        assert!(cf.validate().is_ok());
        #[cfg(not(feature = "zstd"))]
        assert!(matches!(cf.validate(), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn serde_partial_preserves_defaults() {
        let db: DbOptions = serde_json::from_str(r#"{"max_open_files": 2048}"#).unwrap();
        assert_eq!(db.max_open_files, 2048);
        assert!(db.use_wal);
        assert!(db.fs.is_none());

        let cf: ColumnFamilyOptions =
            serde_json::from_str(r#"{"compression": "snappy", "block_size": 8192}"#).unwrap();
        assert_eq!(cf.compression, CompressionType::Snappy);
        assert_eq!(cf.block_size, 8192);
        assert_eq!(cf.max_levels, ColumnFamilyOptions::default().max_levels);
        assert_eq!(cf.memtable_bloom_ratio, 0.0);
        assert!(cf.merge_operator.is_none());
    }
}
