#![forbid(unsafe_code)]
//! 第 2 级容错与稳定性黑盒测试套件入口 (仅通过 `aidb::*` 公开 API 验收).

mod corruption;
mod helpers;
mod oracle_stress;
mod sigkill_recovery;
