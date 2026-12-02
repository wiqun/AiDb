//! 跨 `ColumnFamily` 原子写批 (`WriteBatch`).

use bytes::Bytes;

use crate::db::options::ColumnFamilyHandle;
use crate::manifest::DEFAULT_CF_ID;
use crate::wal::BatchOp;

/// 写管线内部载荷: 单条操作免 `Vec` 堆分配, 多条复用 `WriteBatch` 切片.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WritePayload {
    Single(BatchOp),
    Batch(Vec<BatchOp>),
}

impl WritePayload {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[BatchOp] {
        match self {
            Self::Single(op) => std::slice::from_ref(op),
            Self::Batch(ops) => ops.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

/// 原子批量写操作集合 (支持跨 `ColumnFamily` 混合写入).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteBatch {
    ops: Vec<BatchOp>,
    approx_bytes: usize,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            ops: Vec::with_capacity(capacity),
            approx_bytes: 0,
        }
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.put_cf_id(DEFAULT_CF_ID, key, value);
    }

    pub fn put_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8], value: &[u8]) {
        self.put_cf_id(cf.id(), key, value);
    }

    pub fn delete(&mut self, key: &[u8]) {
        self.delete_cf_id(DEFAULT_CF_ID, key);
    }

    pub fn delete_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8]) {
        self.delete_cf_id(cf.id(), key);
    }

    pub fn merge(&mut self, key: &[u8], operand: &[u8]) {
        self.merge_cf_id(DEFAULT_CF_ID, key, operand);
    }

    pub fn merge_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8], operand: &[u8]) {
        self.merge_cf_id(cf.id(), key, operand);
    }

    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        self.delete_range_cf_id(DEFAULT_CF_ID, start, end);
    }

    pub fn delete_range_cf(&mut self, cf: &ColumnFamilyHandle, start: &[u8], end: &[u8]) {
        self.delete_range_cf_id(cf.id(), start, end);
    }

    /// 零拷贝追加 `Put`, 直接接管 `Bytes` 所有权.
    pub fn put_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes, value: Bytes) {
        self.approx_bytes += key.len() + value.len() + 16;
        self.ops.push(BatchOp::Put {
            cf_id: cf.id(),
            key,
            value,
        });
    }

    /// 零拷贝追加 `Delete`, 直接接管 `Bytes` 所有权.
    pub fn delete_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes) {
        self.approx_bytes += key.len() + 12;
        self.ops.push(BatchOp::Delete {
            cf_id: cf.id(),
            key,
        });
    }

    /// 零拷贝追加 `Merge`, 直接接管 `Bytes` 所有权.
    pub fn merge_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes, operand: Bytes) {
        self.approx_bytes += key.len() + operand.len() + 16;
        self.ops.push(BatchOp::Merge {
            cf_id: cf.id(),
            key,
            operand,
        });
    }

    /// 零拷贝追加 `DeleteRange`, 直接接管 `Bytes` 所有权.
    pub fn delete_range_cf_bytes(&mut self, cf: &ColumnFamilyHandle, start: Bytes, end: Bytes) {
        self.approx_bytes += start.len() + end.len() + 16;
        self.ops.push(BatchOp::DeleteRange {
            cf_id: cf.id(),
            start,
            end,
        });
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn clear(&mut self) {
        self.ops.clear();
        self.approx_bytes = 0;
    }

    pub fn ops(&self) -> &[BatchOp] {
        &self.ops
    }

    pub fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    pub(crate) fn into_ops(self) -> Vec<BatchOp> {
        self.ops
    }

    fn put_cf_id(&mut self, cf_id: u32, key: &[u8], value: &[u8]) {
        self.approx_bytes += key.len() + value.len() + 16;
        self.ops.push(BatchOp::Put {
            cf_id,
            key: Bytes::copy_from_slice(key),
            value: Bytes::copy_from_slice(value),
        });
    }

    fn delete_cf_id(&mut self, cf_id: u32, key: &[u8]) {
        self.approx_bytes += key.len() + 12;
        self.ops.push(BatchOp::Delete {
            cf_id,
            key: Bytes::copy_from_slice(key),
        });
    }

    fn merge_cf_id(&mut self, cf_id: u32, key: &[u8], operand: &[u8]) {
        self.approx_bytes += key.len() + operand.len() + 16;
        self.ops.push(BatchOp::Merge {
            cf_id,
            key: Bytes::copy_from_slice(key),
            operand: Bytes::copy_from_slice(operand),
        });
    }

    fn delete_range_cf_id(&mut self, cf_id: u32, start: &[u8], end: &[u8]) {
        self.approx_bytes += start.len() + end.len() + 16;
        self.ops.push(BatchOp::DeleteRange {
            cf_id,
            start: Bytes::copy_from_slice(start),
            end: Bytes::copy_from_slice(end),
        });
    }
}
