#![forbid(unsafe_code)]
//! AiDb: 纯同步, 零运行时耦合的 Rust 嵌入式 LSM-Tree 存储引擎.

pub mod common;

pub use common::{
    ColumnFamilyOptions, CompactionFilter, CompactionPointReader, CompactionRemovalListener,
    CompressionType, DbOptions, Error, FileSystem, FilterDecision, MergeOperator, MergeOutput,
    PosixFs, ReadOptions, Result, Statistics, StatsSnapshot, WriteOptions,
};
