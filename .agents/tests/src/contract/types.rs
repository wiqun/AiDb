//! 契约层纯数据类型, 配置, 错误枚举与统计快照.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// 统一用户存储契约错误.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractError {
    Io(String),
    Corruption(String),
    Busy(String),
    Locked(String),
    NotFound,
    InvalidArgument(String),
    CfDropped(String),
    BackgroundError(String),
    Unsupported(String),
}

impl fmt::Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "I/O 错误: {msg}"),
            Self::Corruption(msg) => write!(f, "数据损坏: {msg}"),
            Self::Busy(msg) => write!(f, "资源繁忙: {msg}"),
            Self::Locked(msg) => write!(f, "目录锁被占用: {msg}"),
            Self::NotFound => write!(f, "未找到"),
            Self::InvalidArgument(msg) => write!(f, "参数错误: {msg}"),
            Self::CfDropped(msg) => write!(f, "列族已删除: {msg}"),
            Self::BackgroundError(msg) => write!(f, "后台故障: {msg}"),
            Self::Unsupported(msg) => write!(f, "能力未支持: {msg}"),
        }
    }
}

impl std::error::Error for ContractError {}

/// 统一契约结果类型.
pub type ContractResult<T> = Result<T, ContractError>;

/// 块级压缩算法.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContractCompression {
    #[default]
    None,
    Lz4,
    Snappy,
}

/// 引擎通用配置.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub create_if_missing: bool,
    pub error_if_exists: bool,
    pub max_open_files: usize,
    pub use_wal: bool,
    pub write_buffer_size: usize,
    pub max_write_buffer_number: usize,
    pub block_size: usize,
    pub compression: ContractCompression,
    pub bloom_false_positive_rate: f64,
    pub block_cache_capacity: usize,
    pub high_pri_pool_ratio: f64,
    pub level0_compaction_trigger: usize,
    pub level0_slowdown_writes_trigger: usize,
    pub level0_stop_writes_trigger: usize,
    pub max_background_flushes: usize,
    pub max_background_compactions: usize,
    pub tombstone_compaction_ratio: f64,
    pub delayed_write_rate_bytes_per_sec: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self::for_testing()
    }
}

impl EngineConfig {
    /// 面向常规与破坏性功能黑盒的小规模预设 (易于触发 Flush, 多 L0 与 L1+ Compaction).
    pub fn for_testing() -> Self {
        Self {
            create_if_missing: true,
            error_if_exists: false,
            max_open_files: 64,
            use_wal: true,
            write_buffer_size: 64 * 1024,
            max_write_buffer_number: 3,
            block_size: 512,
            compression: ContractCompression::None,
            bloom_false_positive_rate: 0.01,
            block_cache_capacity: 256 * 1024,
            high_pri_pool_ratio: 0.25,
            level0_compaction_trigger: 2,
            level0_slowdown_writes_trigger: 4,
            level0_stop_writes_trigger: 8,
            max_background_flushes: 1,
            max_background_compactions: 1,
            tombstone_compaction_ratio: 0.25,
            delayed_write_rate_bytes_per_sec: 16 * 1024 * 1024,
        }
    }

    /// 面向性能基准对比的对齐预设.
    pub fn for_benchmark() -> Self {
        Self {
            create_if_missing: true,
            error_if_exists: false,
            max_open_files: 1000,
            use_wal: true,
            write_buffer_size: 16 * 1024 * 1024,
            max_write_buffer_number: 4,
            block_size: 4 * 1024,
            compression: ContractCompression::Lz4,
            bloom_false_positive_rate: 0.01,
            block_cache_capacity: 16 * 1024 * 1024,
            high_pri_pool_ratio: 0.25,
            level0_compaction_trigger: 4,
            level0_slowdown_writes_trigger: 8,
            level0_stop_writes_trigger: 16,
            max_background_flushes: 2,
            max_background_compactions: 4,
            tombstone_compaction_ratio: 0.25,
            delayed_write_rate_bytes_per_sec: 64 * 1024 * 1024,
        }
    }
}

/// 多实例共享或隔离资源配置.
#[derive(Debug, Clone)]
pub struct SharedResourceConfig {
    pub block_cache_capacity: usize,
    pub high_pri_pool_ratio: f64,
    pub write_buffer_manager_bytes: Option<usize>,
    pub allow_stall: bool,
}

impl Default for SharedResourceConfig {
    fn default() -> Self {
        Self {
            block_cache_capacity: 1024 * 1024,
            high_pri_pool_ratio: 0.25,
            write_buffer_manager_bytes: None,
            allow_stall: false,
        }
    }
}

/// 契约级盲写合并算子 (`Core` 仅要求返回新值字节).
pub trait ContractMergeOperator: Send + Sync {
    fn name(&self) -> &str;

    fn full_merge(
        &self,
        key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Option<Vec<u8>>;

    fn partial_merge(&self, _key: &[u8], _operands: &[&[u8]]) -> Option<Vec<u8>> {
        None
    }
}

/// 8B 小端 `i64` 累加合并算子.
#[derive(Debug, Default)]
pub struct I64AddMerge;

impl I64AddMerge {
    fn decode_i64(bytes: &[u8]) -> Option<i64> {
        let arr: [u8; 8] = bytes.try_into().ok()?;
        Some(i64::from_le_bytes(arr))
    }
}

impl ContractMergeOperator for I64AddMerge {
    fn name(&self) -> &str {
        "contract_i64_add"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Option<Vec<u8>> {
        let mut acc = existing.and_then(Self::decode_i64).unwrap_or(0);
        for op in operands {
            acc = acc.wrapping_add(Self::decode_i64(op)?);
        }
        Some(acc.to_le_bytes().to_vec())
    }

    fn partial_merge(&self, _key: &[u8], operands: &[&[u8]]) -> Option<Vec<u8>> {
        let mut acc = 0i64;
        for op in operands {
            acc = acc.wrapping_add(Self::decode_i64(op)?);
        }
        Some(acc.to_le_bytes().to_vec())
    }
}

/// 分隔符字节追加合并算子.
#[derive(Debug, Clone, Copy)]
pub struct DelimitedAppendMerge(pub u8);

impl ContractMergeOperator for DelimitedAppendMerge {
    fn name(&self) -> &str {
        "contract_delimited_append"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Option<Vec<u8>> {
        let mut out = existing.map(|v| v.to_vec()).unwrap_or_default();
        for op in operands {
            if !out.is_empty() {
                out.push(self.0);
            }
            out.extend_from_slice(op);
        }
        Some(out)
    }

    fn partial_merge(&self, _key: &[u8], operands: &[&[u8]]) -> Option<Vec<u8>> {
        if operands.len() < 2 {
            return None;
        }
        let mut out = Vec::new();
        for op in operands {
            if !out.is_empty() {
                out.push(self.0);
            }
            out.extend_from_slice(op);
        }
        Some(out)
    }
}

/// 压实过滤决策.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractFilterDecision {
    Keep,
    Remove,
}

/// 契约级基础压实过滤器.
pub trait ContractCompactionFilter: Send + Sync {
    fn name(&self) -> &str;
    fn filter(&self, level: usize, key: &[u8], value: &[u8]) -> ContractFilterDecision;
}

/// 列族声明描述符.
#[derive(Clone)]
pub struct CfSpec {
    pub name: String,
    pub config: EngineConfig,
    pub merge_operator: Option<Arc<dyn ContractMergeOperator>>,
    pub compaction_filter: Option<Arc<dyn ContractCompactionFilter>>,
}

impl CfSpec {
    pub fn new(name: impl Into<String>, config: EngineConfig) -> Self {
        Self {
            name: name.into(),
            config,
            merge_operator: None,
            compaction_filter: None,
        }
    }
}

/// 读选项.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractReadOptions {
    pub fill_cache: bool,
    pub verify_checksums: bool,
    pub lower_bound: Option<Vec<u8>>,
    pub upper_bound: Option<Vec<u8>>,
}

impl Default for ContractReadOptions {
    fn default() -> Self {
        Self {
            fill_cache: true,
            verify_checksums: true,
            lower_bound: None,
            upper_bound: None,
        }
    }
}

/// 写选项.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContractWriteOptions {
    pub sync: bool,
    pub disable_wal: bool,
    pub no_slowdown: bool,
}

/// 原子写批单条操作.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractBatchOp {
    Put {
        cf: String,
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Delete {
        cf: String,
        key: Vec<u8>,
    },
    Merge {
        cf: String,
        key: Vec<u8>,
        operand: Vec<u8>,
    },
    DeleteRange {
        cf: String,
        start: Vec<u8>,
        end: Vec<u8>,
    },
}

/// 跨列族原子写批.
#[derive(Debug, Clone, Default)]
pub struct ContractWriteBatch {
    pub ops: Vec<ContractBatchOp>,
}

impl ContractWriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            ops: Vec::with_capacity(cap),
        }
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.put_cf("default", key, value);
    }

    pub fn put_cf(&mut self, cf: &str, key: &[u8], value: &[u8]) {
        self.ops.push(ContractBatchOp::Put {
            cf: cf.to_string(),
            key: key.to_vec(),
            value: value.to_vec(),
        });
    }

    pub fn delete(&mut self, key: &[u8]) {
        self.delete_cf("default", key);
    }

    pub fn delete_cf(&mut self, cf: &str, key: &[u8]) {
        self.ops.push(ContractBatchOp::Delete {
            cf: cf.to_string(),
            key: key.to_vec(),
        });
    }

    pub fn merge(&mut self, key: &[u8], operand: &[u8]) {
        self.merge_cf("default", key, operand);
    }

    pub fn merge_cf(&mut self, cf: &str, key: &[u8], operand: &[u8]) {
        self.ops.push(ContractBatchOp::Merge {
            cf: cf.to_string(),
            key: key.to_vec(),
            operand: operand.to_vec(),
        });
    }

    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        self.delete_range_cf("default", start, end);
    }

    pub fn delete_range_cf(&mut self, cf: &str, start: &[u8], end: &[u8]) {
        self.ops.push(ContractBatchOp::DeleteRange {
            cf: cf.to_string(),
            start: start.to_vec(),
            end: end.to_vec(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }
}

/// 外部 SST 导入选项.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractIngestOptions {
    pub move_files: bool,
    pub allow_global_seqno: bool,
    pub allow_blocking_flush: bool,
}

impl Default for ContractIngestOptions {
    fn default() -> Self {
        Self {
            move_files: false,
            allow_global_seqno: true,
            allow_blocking_flush: true,
        }
    }
}

/// 统一观测统计快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineStatsSnapshot {
    pub block_cache_hits: u64,
    pub block_cache_misses: u64,
    pub block_cache_high_pri_hits: Option<u64>,
    pub block_cache_high_pri_misses: Option<u64>,
    pub block_cache_data_hits: Option<u64>,
    pub block_cache_data_misses: Option<u64>,
    pub compaction_written_bytes: u64,
    pub wal_written_bytes: u64,
    pub flush_written_bytes: u64,
    pub tombstone_compactions: Option<u64>,
    pub write_stall_rejects: Option<u64>,
}

impl EngineStatsSnapshot {
    pub fn total_written_bytes(&self, prev: &Self) -> u64 {
        self.wal_written_bytes
            .saturating_sub(prev.wal_written_bytes)
            + self
                .flush_written_bytes
                .saturating_sub(prev.flush_written_bytes)
            + self
                .compaction_written_bytes
                .saturating_sub(prev.compaction_written_bytes)
    }

    pub fn total_hit_rate(&self, prev: &Self) -> f64 {
        let hits = self.block_cache_hits.saturating_sub(prev.block_cache_hits);
        let misses = self
            .block_cache_misses
            .saturating_sub(prev.block_cache_misses);
        let total = hits + misses;
        if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        }
    }

    pub fn data_hit_rate(&self, prev: &Self) -> Option<f64> {
        let hits = self
            .block_cache_data_hits?
            .saturating_sub(prev.block_cache_data_hits?);
        let misses = self
            .block_cache_data_misses?
            .saturating_sub(prev.block_cache_data_misses?);
        let total = hits + misses;
        if total == 0 {
            Some(0.0)
        } else {
            Some(hits as f64 / total as f64)
        }
    }
}

/// 数据库目录中的物理文件布局.
#[derive(Debug, Clone, Default)]
pub struct DiskLayout {
    pub wal_files: Vec<PathBuf>,
    pub sst_files: Vec<PathBuf>,
}
