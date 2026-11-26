//! 引擎无关用户存储契约 (`Core` + `Extension`).

pub mod engine;
pub mod extensions;
pub mod types;

pub use engine::{ExternalSstWriter, KvEngine, KvIterator, KvSnapshot};
pub use extensions::{
    ExtCompactionFilterWithReader, ExtDeleteMergeOperator, ExtPointReader, ExtRemovalListener,
    KvEngineExtensions,
};
pub use types::{
    CfSpec, ContractBatchOp, ContractCompactionFilter, ContractCompression, ContractError,
    ContractFilterDecision, ContractIngestOptions, ContractMergeOperator, ContractReadOptions,
    ContractResult, ContractWriteBatch, ContractWriteOptions, DelimitedAppendMerge, DiskLayout,
    EngineConfig, EngineStatsSnapshot, I64AddMerge, SharedResourceConfig,
};
