//! 宿主专有扩展契约 (Layer B, 面向 AiKv 等上层场景).

use std::path::Path;
use std::sync::Arc;

use crate::contract::engine::KvEngine;
use crate::contract::types::{ContractFilterDecision, ContractResult, EngineConfig};

/// 压实期点查只读接口.
pub trait ExtPointReader {
    fn get(&self, user_key: &[u8]) -> ContractResult<Option<Vec<u8>>>;
}

/// 支持压实期点查的扩展过滤器 (用于清理孤儿 Subkey).
pub trait ExtCompactionFilterWithReader: Send + Sync {
    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        reader: &dyn ExtPointReader,
    ) -> ContractFilterDecision;
}

/// 压实丢弃最新 `Put` 键后置监听器.
pub trait ExtRemovalListener: Send + Sync {
    fn on_latest_put_removed(&self, cf_id: u32, user_key: &[u8]);
}

/// 支持折叠转逻辑删除 (`None`) 的扩展合并算子.
pub trait ExtDeleteMergeOperator: Send + Sync {
    fn name(&self) -> &str;
    fn full_merge(
        &self,
        key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Option<Vec<u8>>;
}

/// 扩展列族打开规格.
#[derive(Clone)]
pub struct ExtCfSpec {
    pub name: String,
    pub config: EngineConfig,
    pub filter_with_reader: Option<Arc<dyn ExtCompactionFilterWithReader>>,
    pub removal_listener: Option<Arc<dyn ExtRemovalListener>>,
    pub delete_merge_operator: Option<Arc<dyn ExtDeleteMergeOperator>>,
}

/// 宿主专有扩展契约能力接口.
pub trait KvEngineExtensions: KvEngine {
    fn open_with_extensions(
        path: &Path,
        db_cfg: &EngineConfig,
        cfs: Vec<ExtCfSpec>,
    ) -> ContractResult<Self>;
}
