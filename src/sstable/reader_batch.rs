//! `SSTableReader` 批量点查: 缺块时登记批量读计划, 读回后跳过 Bloom/Index 重扫续算.

use super::*;
use crate::sstable::batch_read::{DataBlockId, DataBlockReadBatch};

#[derive(Debug, Clone, Copy)]
pub(crate) struct SstPreparedPoint {
    handle: BlockHandle,
    target_packed: u64,
    range_del_seq: Option<SequenceNumber>,
}

pub(crate) enum BatchedSstGet {
    Ready(SstLookup),
    NeedsRead(SstPreparedPoint),
}

enum PointHit {
    Done(SstLookup),
    Merge,
}

impl SSTableReader {
    /// 批量点查单表: `BlockCache` 命中直接解析, 缺块时登记读请求并返回已定位计划.
    #[inline(always)]
    pub(crate) fn get_batched(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
        batch: &mut DataBlockReadBatch,
    ) -> Result<BatchedSstGet> {
        let range_del_seq = self.range_tombstones.max_covering_seq(user_key, read_seq);

        if let (Some(policy), Some(filter)) = (&self.filter_policy, &self.filter_data)
            && !policy.key_may_match(user_key, filter)
        {
            if let Some(stats) = &self.statistics {
                stats.bloom_useful.fetch_add(1, AtomicOrdering::Relaxed);
            }
            return Ok(BatchedSstGet::Ready(range_del_fallback(range_del_seq)));
        }

        let target_packed = (!(read_seq << 8) & !0xff) | u64::from(ValueType::Put as u8);
        let Some(handle) = self
            .index_block
            .find_index_handle_parts(user_key, target_packed)?
        else {
            return Ok(BatchedSstGet::Ready(range_del_fallback(range_del_seq)));
        };

        if batch.is_active() {
            let id = self.data_block_id(handle);
            if let Some(res) = batch.with_block(&id, |block| {
                self.seek_point_hit(block, user_key, target_packed, range_del_seq)
            }) {
                let hit = res?;
                return self.resolve_batched_hit(
                    hit,
                    user_key,
                    read_seq,
                    handle,
                    target_packed,
                    range_del_seq,
                    batch,
                );
            }
            if batch.is_pending(&id) {
                return Ok(BatchedSstGet::NeedsRead(SstPreparedPoint {
                    handle,
                    target_packed,
                    range_del_seq,
                }));
            }
            return self.probe_or_defer_handle(
                user_key,
                read_seq,
                handle,
                target_packed,
                range_del_seq,
                Some(id),
                batch,
            );
        }
        self.probe_or_defer_handle(
            user_key,
            read_seq,
            handle,
            target_packed,
            range_del_seq,
            None,
            batch,
        )
    }

    /// 按已定位的数据块计划继续批量点查, 跳过 Bloom 与 Index 重扫.
    #[inline(always)]
    pub(crate) fn get_batched_prepared(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
        plan: SstPreparedPoint,
        batch: &mut DataBlockReadBatch,
    ) -> Result<BatchedSstGet> {
        if batch.is_active() {
            let id = self.data_block_id(plan.handle);
            if let Some(res) = batch.with_block(&id, |block| {
                self.seek_point_hit(block, user_key, plan.target_packed, plan.range_del_seq)
            }) {
                let hit = res?;
                return self.resolve_batched_hit(
                    hit,
                    user_key,
                    read_seq,
                    plan.handle,
                    plan.target_packed,
                    plan.range_del_seq,
                    batch,
                );
            }
            if batch.is_pending(&id) {
                return Ok(BatchedSstGet::NeedsRead(plan));
            }
            return self.probe_or_defer_handle(
                user_key,
                read_seq,
                plan.handle,
                plan.target_packed,
                plan.range_del_seq,
                Some(id),
                batch,
            );
        }
        self.probe_or_defer_handle(
            user_key,
            read_seq,
            plan.handle,
            plan.target_packed,
            plan.range_del_seq,
            None,
            batch,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn probe_or_defer_handle(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
        handle: BlockHandle,
        target_packed: u64,
        range_del_seq: Option<SequenceNumber>,
        batch_id: Option<DataBlockId>,
        batch: &mut DataBlockReadBatch,
    ) -> Result<BatchedSstGet> {
        let cache_key = CacheKey {
            namespace_id: self.block_cache_namespace,
            file_number: self.file_number,
            block_offset: handle.offset,
        };
        let lookup_block = |data_block: &Block| -> Result<Option<PointHit>> {
            self.seek_point_hit(data_block, user_key, target_packed, range_del_seq)
        };
        if let Some(cache) = &self.block_cache {
            let cached_res = match cache.with_parsed::<Block, _>(
                &cache_key,
                BlockPriority::Data,
                lookup_block,
            ) {
                Ok(res) => Some(res),
                Err(Some(raw)) => Some(lookup_block(&Block::from_bytes(raw)?)),
                Err(None) => None,
            };
            if let Some(res) = cached_res {
                let hit = res?;
                return self.resolve_batched_hit(
                    hit,
                    user_key,
                    read_seq,
                    handle,
                    target_packed,
                    range_del_seq,
                    batch,
                );
            }
        }
        let id = match batch_id {
            Some(id) => id,
            None => self.data_block_id(handle),
        };
        self.enqueue_data_block_read(handle, &id, batch)?;
        Ok(BatchedSstGet::NeedsRead(SstPreparedPoint {
            handle,
            target_packed,
            range_del_seq,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn resolve_batched_hit(
        &self,
        hit: Option<PointHit>,
        user_key: &[u8],
        read_seq: SequenceNumber,
        handle: BlockHandle,
        target_packed: u64,
        range_del_seq: Option<SequenceNumber>,
        batch: &mut DataBlockReadBatch,
    ) -> Result<BatchedSstGet> {
        match hit {
            Some(PointHit::Done(res)) => {
                if matches!(res, SstLookup::NotFound) {
                    self.record_bloom_fp();
                }
                Ok(BatchedSstGet::Ready(res))
            }
            Some(PointHit::Merge) => self.resolve_batched_merge(
                user_key,
                read_seq,
                SstPreparedPoint {
                    handle,
                    target_packed,
                    range_del_seq,
                },
                batch,
            ),
            None => {
                self.record_bloom_fp();
                Ok(BatchedSstGet::Ready(range_del_fallback(range_del_seq)))
            }
        }
    }

    fn resolve_batched_merge(
        &self,
        user_key: &[u8],
        read_seq: SequenceNumber,
        plan: SstPreparedPoint,
        batch: &mut DataBlockReadBatch,
    ) -> Result<BatchedSstGet> {
        match self.collect_merge_chain_with(user_key, read_seq, plan.range_del_seq, |handle| {
            let batch_id = if batch.is_active() {
                let id = self.data_block_id(handle);
                if let Some(res) = batch.lookup(&id) {
                    return res.map(Some);
                }
                if batch.is_pending(&id) {
                    return Ok(None);
                }
                Some(id)
            } else {
                None
            };
            let cache_key = CacheKey {
                namespace_id: self.block_cache_namespace,
                file_number: self.file_number,
                block_offset: handle.offset,
            };
            if let Some(cache) = &self.block_cache {
                match cache.get_parsed::<Block>(&cache_key, BlockPriority::Data) {
                    Ok(block) => return Ok(Some(block)),
                    Err(Some(raw)) => {
                        return Ok(Some(Arc::new(Block::from_bytes(raw)?)));
                    }
                    Err(None) => {}
                }
            }
            let id = match batch_id {
                Some(id) => id,
                None => self.data_block_id(handle),
            };
            self.enqueue_data_block_read(handle, &id, batch)?;
            Ok(None)
        })? {
            Some(res) => Ok(BatchedSstGet::Ready(res)),
            None => Ok(BatchedSstGet::NeedsRead(plan)),
        }
    }

    #[inline(always)]
    fn data_block_id(&self, handle: BlockHandle) -> DataBlockId {
        DataBlockId {
            file_number: self.file_number,
            offset: handle.offset,
            size: handle.size,
        }
    }

    #[inline]
    fn enqueue_data_block_read(
        &self,
        handle: BlockHandle,
        id: &DataBlockId,
        batch: &mut DataBlockReadBatch,
    ) -> Result<()> {
        let total_len = checked_block_total_len(handle)?;
        batch.enqueue(
            *id,
            handle,
            total_len,
            Arc::clone(&self.file),
            self.block_cache.clone(),
            self.block_cache_namespace,
            self.file_number,
        );
        Ok(())
    }

    #[inline(always)]
    fn seek_point_hit(
        &self,
        data_block: &Block,
        user_key: &[u8],
        target_packed: u64,
        range_del_seq: Option<SequenceNumber>,
    ) -> Result<Option<PointHit>> {
        data_block.seek_internal_point_parts(user_key, target_packed, self.global_seqno, |k, v| {
            if extract_user_key(k) != user_key {
                return Ok(PointHit::Done(range_del_fallback(range_del_seq)));
            }
            let point_seq = extract_sequence(k)?;
            if range_del_seq.is_some_and(|rseq| point_seq < rseq) {
                return Ok(PointHit::Done(SstLookup::Deleted));
            }
            match extract_value_type(k)? {
                ValueType::Put => Ok(PointHit::Done(SstLookup::Found(v))),
                ValueType::Delete | ValueType::RangeDelete => {
                    Ok(PointHit::Done(SstLookup::Deleted))
                }
                ValueType::Merge => Ok(PointHit::Merge),
            }
        })
    }
}
