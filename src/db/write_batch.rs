//! 跨 `ColumnFamily` 原子写批 (`WriteBatch`) 与紧凑连续缓冲载荷 (`WritePayload`).

use bytes::{Bytes, BytesMut};

use crate::common::Result;
use crate::db::open::op_cf_id;
use crate::db::options::ColumnFamilyHandle;
use crate::manifest::DEFAULT_CF_ID;
use crate::memtable::MemBatchOp;
#[cfg(test)]
use crate::wal::BatchOpRef;
use crate::wal::{BatchOp, BatchOpTag, encode_op_bytes_mut, encode_op_into};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpMeta {
    pub tag: BatchOpTag,
    pub cf_id: u32,
    pub k_start: usize,
    pub k_end: usize,
    pub v_start: usize,
    pub v_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactBatch {
    pub data: Bytes,
    pub metas: Vec<OpMeta>,
    pub all_default_cf: bool,
    pub logical_bytes: u64,
}

impl CompactBatch {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.metas.len()
    }
}

/// 写管线内部载荷: 单条 `Put` 合并一次堆分配并预编码 WAL 线格式, 多条复用连续 `Bytes` 零拷贝切分.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WritePayload {
    SinglePut {
        cf_id: u32,
        k_start: usize,
        k_end: usize,
        v_start: usize,
        buf: Bytes,
    },
    Single(BatchOp),
    Compact(CompactBatch),
}

impl WritePayload {
    #[inline]
    pub(crate) fn single_put(cf_id: u32, key: &[u8], value: &[u8]) -> Result<Self> {
        const SLAB_CAP: usize = 64 * 1024;
        const SLAB_MAX_ENTRY: usize = 8 * 1024;
        let needed = key.len().saturating_add(value.len()).saturating_add(16);
        if needed <= SLAB_MAX_ENTRY {
            thread_local! {
                static VALUE_SLAB: std::cell::RefCell<BytesMut> =
                    std::cell::RefCell::new(BytesMut::with_capacity(SLAB_CAP));
            }
            if let Ok(Some(res)) = VALUE_SLAB.try_with(|cell| {
                let Ok(mut slab) = cell.try_borrow_mut() else {
                    return None;
                };
                if slab.capacity() < needed {
                    *slab = BytesMut::with_capacity(SLAB_CAP);
                }
                match encode_op_bytes_mut(BatchOpTag::Put, cf_id, key, Some(value), &mut slab) {
                    Ok((ks, ke, vs, _)) => Some(Ok((ks, ke, vs, slab.split().freeze()))),
                    Err(e) => Some(Err(e)),
                }
            }) {
                let (k_start, k_end, v_start, buf) = res?;
                return Ok(Self::SinglePut {
                    cf_id,
                    k_start,
                    k_end,
                    v_start,
                    buf,
                });
            }
        }
        let mut buf = BytesMut::with_capacity(needed);
        let (k_start, k_end, v_start, _) =
            encode_op_bytes_mut(BatchOpTag::Put, cf_id, key, Some(value), &mut buf)?;
        Ok(Self::SinglePut {
            cf_id,
            k_start,
            k_end,
            v_start,
            buf: buf.freeze(),
        })
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::SinglePut { .. } | Self::Single(_) => 1,
            Self::Compact(c) => c.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::SinglePut { .. } | Self::Single(_) => false,
            Self::Compact(c) => c.metas.is_empty(),
        }
    }

    #[inline]
    pub(crate) fn logical_bytes(&self) -> u64 {
        match self {
            Self::SinglePut {
                k_start,
                k_end,
                v_start,
                buf,
                ..
            } => ((k_end - k_start) + (buf.len() - v_start)) as u64,
            Self::Single(op) => match op {
                BatchOp::Put { key, value, .. } => (key.len() + value.len()) as u64,
                BatchOp::Delete { key, .. } => key.len() as u64,
                BatchOp::Merge { key, operand, .. } => (key.len() + operand.len()) as u64,
                BatchOp::DeleteRange { start, end, .. } => (start.len() + end.len()) as u64,
            },
            Self::Compact(c) => c.logical_bytes,
        }
    }

    #[inline]
    pub(crate) fn all_default_cf(&self) -> bool {
        match self {
            Self::SinglePut { cf_id, .. } => *cf_id == DEFAULT_CF_ID,
            Self::Single(op) => op_cf_id(op) == DEFAULT_CF_ID,
            Self::Compact(c) => c.all_default_cf,
        }
    }

    #[inline]
    pub(crate) fn wal_preencoded_body(&self) -> Option<&[u8]> {
        match self {
            Self::SinglePut { buf, .. } => Some(buf.as_ref()),
            Self::Compact(c) => Some(c.data.as_ref()),
            Self::Single(_) => None,
        }
    }

    #[inline]
    pub(crate) fn encode_wal_body_to(&self, buf: &mut Vec<u8>) -> crate::common::Result<()> {
        match self {
            Self::SinglePut { buf: raw, .. } => {
                buf.extend_from_slice(raw);
                Ok(())
            }
            Self::Single(op) => encode_op_into(&op.as_ref(), buf),
            Self::Compact(c) => {
                buf.extend_from_slice(&c.data);
                Ok(())
            }
        }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn iter_wal_refs(&self) -> WriteWalIter<'_> {
        match self {
            Self::SinglePut {
                cf_id,
                k_start,
                k_end,
                v_start,
                buf,
            } => WriteWalIter::Single(Some(BatchOpRef::Put {
                cf_id: *cf_id,
                key: &buf[*k_start..*k_end],
                value: &buf[*v_start..],
            })),
            Self::Single(op) => WriteWalIter::Single(Some(op.as_ref())),
            Self::Compact(c) => WriteWalIter::Compact(c.data.as_ref(), c.metas.iter()),
        }
    }

    #[inline]
    pub(crate) fn iter_mem_ops(&self) -> WriteMemIter<'_> {
        match self {
            Self::SinglePut {
                cf_id,
                k_start,
                k_end,
                v_start,
                buf,
            } => WriteMemIter::SinglePut(Some((*cf_id, *k_start, *k_end, *v_start, buf))),
            Self::Single(op) => WriteMemIter::Single(Some(op)),
            Self::Compact(c) => WriteMemIter::Compact(&c.data, c.metas.iter()),
        }
    }
}

#[cfg(test)]
pub(crate) enum WriteWalIter<'a> {
    Single(Option<BatchOpRef<'a>>),
    Compact(&'a [u8], std::slice::Iter<'a, OpMeta>),
}

#[cfg(test)]
impl<'a> Iterator for WriteWalIter<'a> {
    type Item = BatchOpRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(opt) => opt.take(),
            Self::Compact(base, iter) => iter.next().map(|m| match m.tag {
                BatchOpTag::Put => BatchOpRef::Put {
                    cf_id: m.cf_id,
                    key: &base[m.k_start..m.k_end],
                    value: &base[m.v_start..m.v_end],
                },
                BatchOpTag::Delete => BatchOpRef::Delete {
                    cf_id: m.cf_id,
                    key: &base[m.k_start..m.k_end],
                },
                BatchOpTag::Merge => BatchOpRef::Merge {
                    cf_id: m.cf_id,
                    key: &base[m.k_start..m.k_end],
                    operand: &base[m.v_start..m.v_end],
                },
                BatchOpTag::DeleteRange => BatchOpRef::DeleteRange {
                    cf_id: m.cf_id,
                    start: &base[m.k_start..m.k_end],
                    end: &base[m.v_start..m.v_end],
                },
            }),
        }
    }
}

pub(crate) enum WriteMemIter<'a> {
    SinglePut(Option<(u32, usize, usize, usize, &'a Bytes)>),
    Single(Option<&'a BatchOp>),
    Compact(&'a Bytes, std::slice::Iter<'a, OpMeta>),
}

impl<'a> Iterator for WriteMemIter<'a> {
    type Item = (u32, MemBatchOp<'a>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::SinglePut(opt) => opt.take().map(|(cf_id, k_start, k_end, v_start, buf)| {
                (
                    cf_id,
                    MemBatchOp::Put(&buf[k_start..k_end], buf.slice(v_start..)),
                )
            }),
            Self::Single(opt) => opt.take().map(|op| (op_cf_id(op), batch_op_as_mem(op))),
            Self::Compact(data, iter) => {
                let data_ref: &'a Bytes = data;
                iter.next().map(|m| {
                    let base = data_ref.as_ref();
                    let mem_op = match m.tag {
                        BatchOpTag::Put => MemBatchOp::Put(
                            &base[m.k_start..m.k_end],
                            data_ref.slice(m.v_start..m.v_end),
                        ),
                        BatchOpTag::Delete => MemBatchOp::Delete(&base[m.k_start..m.k_end]),
                        BatchOpTag::Merge => MemBatchOp::Merge(
                            &base[m.k_start..m.k_end],
                            data_ref.slice(m.v_start..m.v_end),
                        ),
                        BatchOpTag::DeleteRange => MemBatchOp::DeleteRange(
                            &base[m.k_start..m.k_end],
                            &base[m.v_start..m.v_end],
                        ),
                    };
                    (m.cf_id, mem_op)
                })
            }
        }
    }
}

#[inline]
fn batch_op_as_mem(op: &BatchOp) -> MemBatchOp<'_> {
    match op {
        BatchOp::Put { key, value, .. } => MemBatchOp::Put(key, value.clone()),
        BatchOp::Delete { key, .. } => MemBatchOp::Delete(key),
        BatchOp::Merge { key, operand, .. } => MemBatchOp::Merge(key, operand.clone()),
        BatchOp::DeleteRange { start, end, .. } => MemBatchOp::DeleteRange(start, end),
    }
}

/// 原子批量写操作集合 (支持跨 `ColumnFamily` 混合写入, 内部紧凑连续缓冲).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteBatch {
    data: BytesMut,
    metas: Vec<OpMeta>,
    all_default_cf: bool,
    approx_bytes: usize,
    logical_bytes: u64,
    overflow_err: Option<String>,
}

impl Default for WriteBatch {
    fn default() -> Self {
        Self {
            data: BytesMut::new(),
            metas: Vec::new(),
            all_default_cf: true,
            approx_bytes: 0,
            logical_bytes: 0,
            overflow_err: None,
        }
    }
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            data: BytesMut::with_capacity(capacity.saturating_mul(128).min(256 * 1024)),
            metas: Vec::with_capacity(capacity),
            all_default_cf: true,
            approx_bytes: 0,
            logical_bytes: 0,
            overflow_err: None,
        }
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.push_pair(BatchOpTag::Put, DEFAULT_CF_ID, key, value, 16);
    }

    pub fn put_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8], value: &[u8]) {
        self.push_pair(BatchOpTag::Put, cf.id(), key, value, 16);
    }

    pub fn delete(&mut self, key: &[u8]) {
        self.push_single(BatchOpTag::Delete, DEFAULT_CF_ID, key, 12);
    }

    pub fn delete_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8]) {
        self.push_single(BatchOpTag::Delete, cf.id(), key, 12);
    }

    pub fn merge(&mut self, key: &[u8], operand: &[u8]) {
        self.push_pair(BatchOpTag::Merge, DEFAULT_CF_ID, key, operand, 16);
    }

    pub fn merge_cf(&mut self, cf: &ColumnFamilyHandle, key: &[u8], operand: &[u8]) {
        self.push_pair(BatchOpTag::Merge, cf.id(), key, operand, 16);
    }

    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) {
        self.push_pair(BatchOpTag::DeleteRange, DEFAULT_CF_ID, start, end, 16);
    }

    pub fn delete_range_cf(&mut self, cf: &ColumnFamilyHandle, start: &[u8], end: &[u8]) {
        self.push_pair(BatchOpTag::DeleteRange, cf.id(), start, end, 16);
    }

    /// 零拷贝语义入口: 追加 `Put` 至紧凑批缓冲.
    pub fn put_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes, value: Bytes) {
        self.push_pair(BatchOpTag::Put, cf.id(), &key, &value, 16);
    }

    /// 零拷贝语义入口: 追加 `Delete` 至紧凑批缓冲.
    pub fn delete_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes) {
        self.push_single(BatchOpTag::Delete, cf.id(), &key, 12);
    }

    /// 零拷贝语义入口: 追加 `Merge` 至紧凑批缓冲.
    pub fn merge_cf_bytes(&mut self, cf: &ColumnFamilyHandle, key: Bytes, operand: Bytes) {
        self.push_pair(BatchOpTag::Merge, cf.id(), &key, &operand, 16);
    }

    /// 零拷贝语义入口: 追加 `DeleteRange` 至紧凑批缓冲.
    pub fn delete_range_cf_bytes(&mut self, cf: &ColumnFamilyHandle, start: Bytes, end: Bytes) {
        self.push_pair(BatchOpTag::DeleteRange, cf.id(), &start, &end, 16);
    }

    pub fn len(&self) -> usize {
        self.metas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.metas.is_empty()
    }

    pub fn clear(&mut self) {
        self.data.clear();
        self.metas.clear();
        self.all_default_cf = true;
        self.approx_bytes = 0;
        self.logical_bytes = 0;
        self.overflow_err = None;
    }

    pub fn approx_bytes(&self) -> usize {
        self.approx_bytes
    }

    pub(crate) fn validate_bounds(&self) -> Result<()> {
        if let Some(msg) = &self.overflow_err {
            return Err(crate::common::Error::InvalidArgument(msg.clone()));
        }
        Ok(())
    }

    pub(crate) fn into_payload(self) -> WritePayload {
        WritePayload::Compact(CompactBatch {
            data: self.data.freeze(),
            metas: self.metas,
            all_default_cf: self.all_default_cf,
            logical_bytes: self.logical_bytes,
        })
    }

    #[inline]
    fn push_pair(&mut self, tag: BatchOpTag, cf_id: u32, a: &[u8], b: &[u8], overhead: usize) {
        if cf_id != DEFAULT_CF_ID {
            self.all_default_cf = false;
        }
        let (k_start, k_end, v_start, v_end) =
            match encode_op_bytes_mut(tag, cf_id, a, Some(b), &mut self.data) {
                Ok(bounds) => bounds,
                Err(crate::common::Error::InvalidArgument(msg)) => {
                    if self.overflow_err.is_none() {
                        self.overflow_err = Some(msg);
                    }
                    return;
                }
                Err(e) => {
                    if self.overflow_err.is_none() {
                        self.overflow_err = Some(e.to_string());
                    }
                    return;
                }
            };
        self.approx_bytes += a.len() + b.len() + overhead;
        self.logical_bytes += (a.len() + b.len()) as u64;
        self.metas.push(OpMeta {
            tag,
            cf_id,
            k_start,
            k_end,
            v_start,
            v_end,
        });
    }

    #[inline]
    fn push_single(&mut self, tag: BatchOpTag, cf_id: u32, a: &[u8], overhead: usize) {
        if cf_id != DEFAULT_CF_ID {
            self.all_default_cf = false;
        }
        let (k_start, k_end, v_start, v_end) =
            match encode_op_bytes_mut(tag, cf_id, a, None, &mut self.data) {
                Ok(bounds) => bounds,
                Err(crate::common::Error::InvalidArgument(msg)) => {
                    if self.overflow_err.is_none() {
                        self.overflow_err = Some(msg);
                    }
                    return;
                }
                Err(e) => {
                    if self.overflow_err.is_none() {
                        self.overflow_err = Some(e.to_string());
                    }
                    return;
                }
            };
        self.approx_bytes += a.len() + overhead;
        self.logical_bytes += a.len() as u64;
        self.metas.push(OpMeta {
            tag,
            cf_id,
            k_start,
            k_end,
            v_start,
            v_end,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_slab_splits_across_64k_boundary_and_bypasses_large_values() {
        let mut payloads = Vec::with_capacity(210);
        for i in 0..200u32 {
            let key = format!("slab_key_{i:04}");
            let val = vec![(i % 251) as u8; 1024];
            payloads.push((
                key.clone(),
                val.clone(),
                WritePayload::single_put(0, key.as_bytes(), &val).expect("single_put"),
            ));
        }
        let big_key = b"big_key".to_vec();
        let big_val = vec![0xABu8; 16 * 1024];
        payloads.push((
            String::from("big_key"),
            big_val.clone(),
            WritePayload::single_put(0, &big_key, &big_val).expect("single_put"),
        ));

        for (expected_k, expected_v, p) in &payloads {
            let wal_ops: Vec<_> = p.iter_wal_refs().collect();
            assert_eq!(wal_ops.len(), 1);
            match wal_ops[0] {
                BatchOpRef::Put { cf_id, key, value } => {
                    assert_eq!(cf_id, 0);
                    assert_eq!(key, expected_k.as_bytes());
                    assert_eq!(value, expected_v.as_slice());
                }
                _ => panic!("expected Put"),
            }

            let mem_ops: Vec<_> = p.iter_mem_ops().collect();
            assert_eq!(mem_ops.len(), 1);
            match &mem_ops[0] {
                (cf_id, MemBatchOp::Put(key, value)) => {
                    assert_eq!(*cf_id, 0);
                    assert_eq!(*key, expected_k.as_bytes());
                    assert_eq!(value.as_ref(), expected_v.as_slice());
                }
                _ => panic!("expected MemBatchOp::Put"),
            }
        }
    }

    #[test]
    fn write_batch_preencoded_body_decodes_as_valid_wal_batch_record() {
        let mut wb = WriteBatch::new();
        wb.put(b"k1", b"v1");
        wb.delete(b"k2");
        wb.merge(b"k3", b"op");
        wb.delete_range(b"a", b"z");
        let big_k = vec![b'K'; 70_000];
        let big_v = vec![b'V'; 80_000];
        wb.put(&big_k, &big_v);

        let payload = wb.into_payload();
        let body = payload.wal_preencoded_body().expect("compact body");
        let hdr = crate::wal::encode_batch_header(42, payload.len()).expect("hdr");
        let mut raw = Vec::with_capacity(hdr.len() + body.len());
        raw.extend_from_slice(&hdr);
        raw.extend_from_slice(body);

        let decoded = crate::wal::BatchRecord::decode(&raw).expect("decode");
        assert_eq!(decoded.first_seq, 42);
        assert_eq!(decoded.ops.len(), 5);
        assert!(matches!(
            &decoded.ops[4],
            BatchOp::Put { cf_id: 0, key, value } if key.as_ref() == big_k.as_slice() && value.as_ref() == big_v.as_slice()
        ));
    }

    #[test]
    fn single_put_preencoded_body_matches_write_batch_and_decodes_in_wal() {
        let big_val = vec![0xCDu8; 16 * 1024];
        let cases: &[(u32, &[u8], &[u8])] = &[
            (0, b"k_small", b"v_small"),
            (0, b"", b""),
            (7, b"cf_key", b"cf_val"),
            (3, b"big_key", &big_val),
        ];

        for &(cf_id, key, val) in cases {
            let payload = WritePayload::single_put(cf_id, key, val).expect("single_put");
            let body = payload
                .wal_preencoded_body()
                .expect("SinglePut must expose preencoded WAL body");

            let mut wb = WriteBatch::new();
            let cf = ColumnFamilyHandle::new(cf_id, format!("cf_{cf_id}"));
            wb.put_cf(&cf, key, val);
            let wb_payload = wb.into_payload();
            assert_eq!(body, wb_payload.wal_preencoded_body().expect("wb body"));

            let hdr = crate::wal::encode_batch_header(10, 1).expect("hdr");
            let mut raw = Vec::with_capacity(hdr.len() + body.len());
            raw.extend_from_slice(&hdr);
            raw.extend_from_slice(body);
            let decoded = crate::wal::BatchRecord::decode(&raw).expect("decode");
            assert_eq!(decoded.first_seq, 10);
            assert_eq!(decoded.ops.len(), 1);
            assert!(matches!(
                &decoded.ops[0],
                BatchOp::Put { cf_id: cid, key: k, value: v }
                    if *cid == cf_id && k.as_ref() == key && v.as_ref() == val
            ));

            let mem_ops: Vec<_> = payload.iter_mem_ops().collect();
            assert_eq!(mem_ops.len(), 1);
            assert!(matches!(
                &mem_ops[0],
                (cid, MemBatchOp::Put(k, v))
                    if *cid == cf_id && *k == key && v.as_ref() == val
            ));
        }
    }
}
