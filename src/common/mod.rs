//! 基础公共组件: 错误类型, 配置模型, 键/帧编码, 同步文件系统, 扩展 Trait 与原子统计.

pub mod codec;
pub mod error;
pub mod extensions;
pub mod fault_fs;
pub mod fs;
pub mod key;
pub mod log_frame;
pub mod lookup;
pub mod options;
pub mod range_tombstone;
pub mod statistics;

#[cfg(test)]
pub(crate) mod test_util;

pub use codec::{
    crc32c, crc32c_extend, decode_varint32, decode_varint64, encode_varint32, encode_varint64,
    mask_crc, masked_crc32c, unmask_crc,
};
pub use error::{Error, Result};
pub use extensions::{
    CompactionFilter, CompactionPointReader, CompactionRemovalListener, FilterDecision,
    InternalIterator, MergeOperator, MergeOutput,
};
pub use fault_fs::{FaultFs, FaultRule};
pub use fs::{
    FileLock, FileReadRequest, FileSystem, PosixFs, RandomAccessFile, ReadSpan, SequentialFile,
    WritableFile,
};
pub use key::{
    K_TYPE_SEEK, MAX_SEQUENCE, SEQUENCE_LIMIT, SequenceNumber, ValueType, check_sequence,
    compare_internal_key, decode_internal_key, encode_internal_key, encode_internal_key_buffered,
    extract_sequence, extract_user_key, extract_value_type,
};
pub use log_frame::{
    LOG_BLOCK_SIZE, LOG_HEADER_SIZE, LogFrameReader, LogFrameWriter, LogSink, LogSource,
    ReadFrameOutcome, RecordType,
};
pub use lookup::PointLookup;
pub use options::{
    ColumnFamilyOptions, CompressionType, DbOptions, ReadOptions, SliceTransform, WriteOptions,
};
pub use range_tombstone::{
    FragmentedRangeTombstones, RangeTombstone, TombstoneFragment, range_covers, range_overlaps,
};
pub use statistics::{
    AtomicHistogram, DbOp, HistogramSnapshot, Statistics, StatsSnapshot, WriteStallKind,
};
