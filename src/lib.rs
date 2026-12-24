#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
//! AiDb: 纯同步, 零运行时耦合的 Rust 嵌入式 LSM-Tree 存储引擎.

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod cache;
pub mod common;
pub mod compaction;
pub mod db;
pub mod manifest;
pub mod memtable;
pub mod sstable;
pub mod wal;

pub use cache::{
    BlockCache, BlockCacheConfig, BlockPriority, CacheKey, CacheStats, PinGuard, TableCache,
    TableCacheKey, WriteBufferManager,
};
pub use common::{
    ColumnFamilyOptions, CompactionFilter, CompactionPointReader, CompactionRemovalListener,
    CompressionType, DbOptions, Error, FileReadRequest, FileSystem, FilterDecision, MergeOperator,
    MergeOutput, PointLookup, PosixFs, ReadOptions, ReadSpan, Result, SliceTransform, Statistics,
    StatsSnapshot, WriteOptions,
};
pub use compaction::{
    CompactionExecutionContext, CompactionJob, CompactionOutput, CompactionPicker,
    CompactionReason, CompactionTask, KeyMergeProcessor, KeyProcessOutcome, LevelConcatIterator,
    MergingIterator, ProcessedEntry, SubcompactionRange,
};
pub use db::{
    CfLevelMetrics, CfMetrics, Checkpoint, ColumnFamilyDescriptor, ColumnFamilyHandle, DB,
    DBIterator, DBSharedResources, IngestExternalFileOptions, PinnableSlice, Snapshot,
    StorageMetrics, WriteBatch,
};
pub use manifest::{
    ColumnFamilyMeta, CreateColumnFamilyEdit, DEFAULT_CF_ID, DEFAULT_CF_NAME, FileMetaData,
    ManifestConfig, Version, VersionEdit, VersionSet,
};
pub use memtable::{ImmutableMemTable, MemLookup, MemTable, MemTableIterator, MemTableStats};
pub use sstable::{
    BlockHandle, BlockedBloom2FilterPolicy, BlockedBloomFilterPolicy, ExternalSstInfo,
    FilterPolicy, Footer, SSTableBuilder, SSTableBuilderOptions, SSTableIterator,
    SSTableOpenOptions, SSTableReader, SstBuildOutput, SstFileWriter, SstLookup, SstProperties,
};
pub use wal::{
    AppendOutcome, BatchOp, BatchOpRef, BatchOpTag, BatchRecord, RecoveredBatch, RecoveryReport,
    WALManager, WalConfig, WalFileMeta, WalRecoveryIter,
};
