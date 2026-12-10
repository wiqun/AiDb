#![forbid(unsafe_code)]
//! 第 1 级常规功能黑盒测试套件入口 (仅通过 `aidb::*` 公开 API 验收).

mod core_lifecycle_cf;
mod core_merge_filter_ops;
mod core_snapshot_iter;
mod ext_aidb_callbacks;
mod helpers;
