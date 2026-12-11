//! 预写日志组件: 批级逻辑载荷编解码, 顺序持久化与流式崩溃恢复.

pub mod manager;
pub mod record;
pub mod recovery;

pub use manager::{
    AppendOutcome, WALManager, WalConfig, WalFileMeta, WalMetricsHandle, parse_wal_filename,
    scan_wal_files, wal_path,
};
pub use record::{
    BatchOp, BatchOpRef, BatchOpTag, BatchRecord, encode_batch_header, encode_batch_refs,
    encode_op_bytes_mut, encode_op_into,
};
pub use recovery::{RecoveredBatch, RecoveryReport, WalRecoveryIter};
