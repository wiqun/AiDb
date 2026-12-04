//! 跨层统一的多版本点查结果 (`PointLookup`).

use bytes::Bytes;

/// 内存表与静态排序表共用的点查语义结果 (`operands` 按写入时间从旧到新排列).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PointLookup {
    /// 目标键在当前可见范围内不存在.
    NotFound,
    /// 命中最新 `Put` 基值且前方无未折叠 `MergeOperand`.
    Found(Bytes),
    /// 命中点删除或范围删除墓碑.
    Deleted,
    /// 命中基底 `Put` 及叠加其上的 `MergeOperand` 列表.
    MergeWithBase { base: Bytes, operands: Vec<Bytes> },
    /// 命中删除墓碑及叠加其上的 `MergeOperand` 列表.
    MergeWithDeletion { operands: Vec<Bytes> },
    /// 仅命中部分 `MergeOperand`, 需继续向更旧层查找基底或墓碑.
    MergePartial { operands: Vec<Bytes> },
}
