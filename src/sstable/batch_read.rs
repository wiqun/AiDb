//! 批量读共享状态: 收集点查/预读的数据块请求, 通过 `FileSystem::read_multi_at` 一次提交并按原校验路径解码.

use std::sync::Arc;

use bytes::Bytes;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::cache::{BlockCache, BlockPriority, CacheKey};
use crate::common::{
    Error, FileReadRequest, FileSystem, RandomAccessFile, ReadOptions, ReadSpan, Result,
};
use crate::sstable::block::Block;
use crate::sstable::format::{BlockHandle, decode_raw_block_owned};

/// 单次批量读上下文中唯一标识一个 SST DataBlock 的键.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DataBlockId {
    pub file_number: u64,
    pub offset: u64,
    pub size: u64,
}

struct PendingDataBlockRead {
    id: DataBlockId,
    handle: BlockHandle,
    total_len: usize,
    file: Arc<dyn RandomAccessFile>,
    block_cache: Option<Arc<BlockCache>>,
    block_cache_namespace: u64,
    file_number: u64,
}

/// `multi_get` 与预读共用的数据块批量加载器.
const LINEAR_PENDING_DEDUP_LIMIT: usize = 8;
const LINEAR_RESULT_LOOKUP_LIMIT: usize = 8;

#[derive(Default)]
pub(crate) struct DataBlockReadBatch {
    pending: Vec<PendingDataBlockRead>,
    pending_ids: Option<FxHashSet<DataBlockId>>,
    results: Vec<(DataBlockId, Result<Arc<Block>>)>,
    results_by_id: Option<FxHashMap<DataBlockId, usize>>,
}

impl DataBlockReadBatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn result_index(&self, id: &DataBlockId) -> Option<usize> {
        if self.results.is_empty() {
            return None;
        }
        if let Some(index) = &self.results_by_id {
            index.get(id).copied()
        } else {
            self.results.iter().position(|(key, _)| key == id)
        }
    }

    #[inline]
    pub(crate) fn lookup(&self, id: &DataBlockId) -> Option<Result<Arc<Block>>> {
        self.result_index(id).map(|idx| match &self.results[idx].1 {
            Ok(block) => Ok(Arc::clone(block)),
            Err(err) => Err(err.clone_error()),
        })
    }

    #[inline]
    pub(crate) fn with_block<R>(
        &self,
        id: &DataBlockId,
        f: impl FnOnce(&Arc<Block>) -> Result<R>,
    ) -> Option<Result<R>> {
        let idx = self.result_index(id)?;
        Some(match &self.results[idx].1 {
            Ok(block) => f(block),
            Err(err) => Err(err.clone_error()),
        })
    }

    #[inline]
    fn store_result(&mut self, id: DataBlockId, result: Result<Arc<Block>>) {
        if let Some(index) = &mut self.results_by_id {
            let idx = self.results.len();
            self.results.push((id, result));
            index.insert(id, idx);
            return;
        }
        if self.results.len() >= LINEAR_RESULT_LOOKUP_LIMIT {
            let mut index = FxHashMap::default();
            for (idx, (key, _)) in self.results.iter().enumerate() {
                index.insert(*key, idx);
            }
            let idx = self.results.len();
            index.insert(id, idx);
            self.results.push((id, result));
            self.results_by_id = Some(index);
        } else {
            self.results.push((id, result));
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[inline]
    pub(crate) fn is_pending(&self, id: &DataBlockId) -> bool {
        match &self.pending_ids {
            Some(ids) => ids.contains(id),
            None => self.pending.iter().any(|p| p.id == *id),
        }
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        !self.results.is_empty() || !self.pending.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn enqueue(
        &mut self,
        id: DataBlockId,
        handle: BlockHandle,
        total_len: usize,
        file: Arc<dyn RandomAccessFile>,
        block_cache: Option<Arc<BlockCache>>,
        block_cache_namespace: u64,
        file_number: u64,
    ) {
        if let Some(ids) = &mut self.pending_ids {
            if !ids.insert(id) {
                return;
            }
        } else {
            if self.pending.iter().any(|p| p.id == id) {
                return;
            }
            if self.pending.len() >= LINEAR_PENDING_DEDUP_LIMIT {
                let mut ids = FxHashSet::default();
                for p in &self.pending {
                    ids.insert(p.id);
                }
                ids.insert(id);
                self.pending_ids = Some(ids);
            }
        }
        self.pending.push(PendingDataBlockRead {
            id,
            handle,
            total_len,
            file,
            block_cache,
            block_cache_namespace,
            file_number,
        });
    }

    /// 将当前轮收集的跨文件数据块请求合并提交并解码, 结果与错误按请求项独立保存.
    pub(crate) fn execute_pending(&mut self, fs: &dyn FileSystem, read_opts: &ReadOptions) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_ids = None;
        if pending.len() == 1 {
            if let Some(p) = pending.into_iter().next() {
                let requests = [FileReadRequest {
                    file: p.file.as_ref(),
                    span: ReadSpan::new(p.handle.offset, p.total_len),
                }];
                let raw_result = fs
                    .read_multi_at(&requests)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| {
                        Err(Error::InvalidState("batch read returned no results".into()))
                    });
                let decoded = raw_result.and_then(|raw| decode_batched_block(&p, raw, read_opts));
                self.store_result(p.id, decoded);
            }
            return;
        }
        let requests: Vec<FileReadRequest<'_>> = pending
            .iter()
            .map(|p| FileReadRequest {
                file: p.file.as_ref(),
                span: ReadSpan::new(p.handle.offset, p.total_len),
            })
            .collect();
        let results = fs.read_multi_at(&requests);
        drop(requests);
        let mut results = results.into_iter();
        for p in pending {
            let raw_result = results.next().unwrap_or_else(|| {
                Err(Error::InvalidState(
                    "batch read returned fewer results than requests".into(),
                ))
            });
            let decoded = raw_result.and_then(|raw| decode_batched_block(&p, raw, read_opts));
            self.store_result(p.id, decoded);
        }
    }
}

fn decode_batched_block(
    pending: &PendingDataBlockRead,
    raw: Bytes,
    read_opts: &ReadOptions,
) -> Result<Arc<Block>> {
    if raw.len() != pending.total_len {
        return Err(Error::Corruption(format!(
            "batch data block at offset {} returned {} bytes, expected {}",
            pending.handle.offset,
            raw.len(),
            pending.total_len
        )));
    }
    let payload = decode_raw_block_owned(raw, pending.handle.offset, read_opts.verify_checksums)?;
    let block = Arc::new(Block::from_bytes(payload.clone())?);
    if read_opts.fill_cache
        && let Some(cache) = &pending.block_cache
    {
        let key = CacheKey {
            namespace_id: pending.block_cache_namespace,
            file_number: pending.file_number,
            block_offset: pending.handle.offset,
        };
        cache.insert_parsed(key, payload, Arc::clone(&block), BlockPriority::Data);
    }
    Ok(block)
}
