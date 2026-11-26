//! 快照安全分段归并, `MergeOperator` 折叠与 `CompactionFilter` 过滤状态机.

use std::sync::Arc;

use crate::common::{
    CompactionFilter, CompactionPointReader, FilterDecision, FragmentedRangeTombstones,
    MAX_SEQUENCE, MergeOperator, MergeOutput, Result, SequenceNumber, ValueType,
    encode_internal_key,
};

/// 经状态机处理后准备落盘的单条内部记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessedEntry {
    pub internal_key: Vec<u8>,
    pub value: Vec<u8>,
}

/// 单个 `user_key` 经归并状态机处理后的输出摘要.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyProcessOutcome {
    pub entries: Vec<ProcessedEntry>,
    pub removed_latest_put: bool,
}

/// 面向单 `user_key` 多版本流的快照安全归并处理器.
pub struct KeyMergeProcessor<'a> {
    pub output_level: usize,
    pub is_bottommost: bool,
    pub snapshots: &'a [SequenceNumber],
    pub range_tombstones: &'a FragmentedRangeTombstones,
    pub merge_operator: Option<&'a Arc<dyn MergeOperator>>,
    pub compaction_filter: Option<&'a Arc<dyn CompactionFilter>>,
    pub point_reader: Option<&'a Arc<dyn CompactionPointReader>>,
}

impl<'a> KeyMergeProcessor<'a> {
    /// 处理同一 `user_key` 按 `seq DESC` 排列的版本列表.
    pub fn process_user_key(
        &self,
        user_key: &[u8],
        versions: &[(SequenceNumber, ValueType, &[u8])],
    ) -> Result<KeyProcessOutcome> {
        let mut outcome = KeyProcessOutcome::default();
        if versions.is_empty() {
            return Ok(outcome);
        }

        let earliest_snap = self.snapshots.first().copied().unwrap_or(MAX_SEQUENCE);
        let mut idx = 0usize;
        let mut is_latest_visible = true;

        while idx < versions.len() {
            let stripe = self.stripe_of(versions[idx].0);
            let mut end = idx + 1;
            while end < versions.len() && self.stripe_of(versions[end].0) == stripe {
                end += 1;
            }
            let has_older = end < versions.len();
            let produced = self.process_stripe(
                user_key,
                stripe,
                &versions[idx..end],
                has_older,
                earliest_snap,
                is_latest_visible,
                &mut outcome,
            )?;
            if produced {
                is_latest_visible = false;
            }
            idx = end;
        }

        Ok(outcome)
    }

    fn stripe_of(&self, seq: SequenceNumber) -> usize {
        self.snapshots.partition_point(|&s| s < seq)
    }

    fn stripe_upper_bound(&self, stripe: usize) -> SequenceNumber {
        self.snapshots.get(stripe).copied().unwrap_or(MAX_SEQUENCE)
    }

    #[allow(clippy::too_many_arguments)]
    fn process_stripe(
        &self,
        user_key: &[u8],
        stripe: usize,
        chunk: &[(SequenceNumber, ValueType, &[u8])],
        has_older: bool,
        earliest_snap: SequenceNumber,
        is_latest_visible: bool,
        outcome: &mut KeyProcessOutcome,
    ) -> Result<bool> {
        let same_stripe_rdel = self
            .range_tombstones
            .max_covering_seq(user_key, self.stripe_upper_bound(stripe))
            .filter(|&rseq| self.stripe_of(rseq) == stripe);

        let mut merge_ops: Vec<(SequenceNumber, &[u8])> = Vec::new();
        let mut resolved_with_base = false;
        let mut produced_any = false;

        for &(seq, vtype, val) in chunk {
            if same_stripe_rdel.is_some_and(|rseq| seq < rseq) {
                if !merge_ops.is_empty() {
                    let top_seq = merge_ops[0].0;
                    let can_drop = self.can_drop_tombstone(top_seq, has_older, earliest_snap);
                    self.resolve_full_merge(
                        user_key,
                        top_seq,
                        None,
                        &merge_ops,
                        is_latest_visible,
                        can_drop,
                        outcome,
                    )?;
                }
                resolved_with_base = true;
                produced_any = true;
                break;
            }

            match vtype {
                ValueType::Put => {
                    if merge_ops.is_empty() {
                        let can_drop = self.can_drop_tombstone(seq, has_older, earliest_snap);
                        self.emit_put_with_filter(
                            user_key,
                            seq,
                            val,
                            is_latest_visible,
                            can_drop,
                            outcome,
                        );
                    } else {
                        let top_seq = merge_ops[0].0;
                        let can_drop = self.can_drop_tombstone(top_seq, has_older, earliest_snap);
                        self.resolve_full_merge(
                            user_key,
                            top_seq,
                            Some(val),
                            &merge_ops,
                            is_latest_visible,
                            can_drop,
                            outcome,
                        )?;
                    }
                    resolved_with_base = true;
                    produced_any = true;
                    break;
                }
                ValueType::Delete => {
                    if merge_ops.is_empty() {
                        if !self.can_drop_tombstone(seq, has_older, earliest_snap) {
                            Self::push_entry(outcome, user_key, seq, ValueType::Delete, &[]);
                        }
                    } else {
                        let top_seq = merge_ops[0].0;
                        let can_drop = self.can_drop_tombstone(top_seq, has_older, earliest_snap);
                        self.resolve_full_merge(
                            user_key,
                            top_seq,
                            None,
                            &merge_ops,
                            is_latest_visible,
                            can_drop,
                            outcome,
                        )?;
                    }
                    resolved_with_base = true;
                    produced_any = true;
                    break;
                }
                ValueType::Merge => {
                    if self.merge_operator.is_some() {
                        merge_ops.push((seq, val));
                    } else {
                        Self::push_entry(outcome, user_key, seq, ValueType::Merge, val);
                        produced_any = true;
                    }
                }
                ValueType::RangeDelete => {}
            }
        }

        if !resolved_with_base && !merge_ops.is_empty() {
            let top_seq = merge_ops[0].0;
            if self.is_bottommost && !has_older {
                let can_drop = self.can_drop_tombstone(top_seq, has_older, earliest_snap);
                self.resolve_full_merge(
                    user_key,
                    top_seq,
                    None,
                    &merge_ops,
                    is_latest_visible,
                    can_drop,
                    outcome,
                )?;
            } else {
                self.resolve_partial_merge(user_key, &merge_ops, outcome)?;
            }
            produced_any = true;
        }

        Ok(produced_any || same_stripe_rdel.is_some())
    }

    fn can_drop_tombstone(
        &self,
        seq: SequenceNumber,
        has_older: bool,
        earliest_snap: SequenceNumber,
    ) -> bool {
        self.is_bottommost && !has_older && seq <= earliest_snap
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_full_merge(
        &self,
        user_key: &[u8],
        top_seq: SequenceNumber,
        base: Option<&[u8]>,
        merge_ops_desc: &[(SequenceNumber, &[u8])],
        is_latest_visible: bool,
        can_drop_tombstone: bool,
        outcome: &mut KeyProcessOutcome,
    ) -> Result<()> {
        let Some(op) = self.merge_operator else {
            return Ok(());
        };
        let ops_asc: Vec<&[u8]> = merge_ops_desc.iter().rev().map(|&(_, v)| v).collect();
        match op.full_merge(user_key, base, &ops_asc)? {
            MergeOutput::Put(merged) => {
                self.emit_put_with_filter(
                    user_key,
                    top_seq,
                    &merged,
                    is_latest_visible,
                    can_drop_tombstone,
                    outcome,
                );
            }
            MergeOutput::Delete => {
                if !can_drop_tombstone {
                    Self::push_entry(outcome, user_key, top_seq, ValueType::Delete, &[]);
                }
            }
        }
        Ok(())
    }

    fn resolve_partial_merge(
        &self,
        user_key: &[u8],
        merge_ops_desc: &[(SequenceNumber, &[u8])],
        outcome: &mut KeyProcessOutcome,
    ) -> Result<()> {
        if let Some(op) = self.merge_operator
            && merge_ops_desc.len() >= 2
        {
            let ops_asc: Vec<&[u8]> = merge_ops_desc.iter().rev().map(|&(_, v)| v).collect();
            if let Some(merged) = op.partial_merge(user_key, &ops_asc)? {
                let top_seq = merge_ops_desc[0].0;
                Self::push_entry(outcome, user_key, top_seq, ValueType::Merge, &merged);
                return Ok(());
            }
        }
        for &(seq, val) in merge_ops_desc {
            Self::push_entry(outcome, user_key, seq, ValueType::Merge, val);
        }
        Ok(())
    }

    fn emit_put_with_filter(
        &self,
        user_key: &[u8],
        seq: SequenceNumber,
        val: &[u8],
        is_latest_visible: bool,
        can_drop_tombstone: bool,
        outcome: &mut KeyProcessOutcome,
    ) {
        if let Some(filter) = self.compaction_filter {
            let decision = match self.point_reader {
                Some(reader) => {
                    filter.filter_with_reader(self.output_level, user_key, val, reader.as_ref())
                }
                None => filter.filter(self.output_level, user_key, val),
            };
            if decision == FilterDecision::Remove {
                if is_latest_visible {
                    outcome.removed_latest_put = true;
                }
                if !can_drop_tombstone {
                    Self::push_entry(outcome, user_key, seq, ValueType::Delete, &[]);
                }
                return;
            }
        }
        Self::push_entry(outcome, user_key, seq, ValueType::Put, val);
    }

    fn push_entry(
        outcome: &mut KeyProcessOutcome,
        user_key: &[u8],
        seq: SequenceNumber,
        vtype: ValueType,
        val: &[u8],
    ) {
        outcome.entries.push(ProcessedEntry {
            internal_key: encode_internal_key(user_key, seq, vtype),
            value: val.to_vec(),
        });
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::common::{RangeTombstone, decode_internal_key};

    fn empty_rt() -> FragmentedRangeTombstones {
        FragmentedRangeTombstones::default()
    }

    fn decode_entries(out: &KeyProcessOutcome) -> Vec<(SequenceNumber, ValueType, Vec<u8>)> {
        out.entries
            .iter()
            .map(|e| {
                let (_, seq, vtype) = decode_internal_key(&e.internal_key).expect("decode");
                (seq, vtype, e.value.clone())
            })
            .collect()
    }

    #[test]
    fn snapshot_stripes_preserve_visible_versions_and_drop_shadowed() {
        let rt = empty_rt();
        let snaps = [15u64, 35];
        let proc = KeyMergeProcessor {
            output_level: 1,
            is_bottommost: false,
            snapshots: &snaps,
            range_tombstones: &rt,
            merge_operator: None,
            compaction_filter: None,
            point_reader: None,
        };
        let versions = vec![
            (50, ValueType::Put, b"v50".as_slice()),
            (40, ValueType::Put, b"v40".as_slice()),
            (30, ValueType::Delete, b"".as_slice()),
            (20, ValueType::Put, b"v20".as_slice()),
            (10, ValueType::Put, b"v10".as_slice()),
        ];
        let out = proc.process_user_key(b"k", &versions).expect("ok");
        assert_eq!(
            decode_entries(&out),
            vec![
                (50, ValueType::Put, b"v50".to_vec()),
                (30, ValueType::Delete, Vec::new()),
                (10, ValueType::Put, b"v10".to_vec()),
            ]
        );
        assert!(!out.removed_latest_put);
    }

    #[test]
    fn bottommost_drops_delete_only_below_earliest_snapshot() {
        let rt = empty_rt();
        let snaps = [25u64];
        let versions = vec![
            (30, ValueType::Delete, b"".as_slice()),
            (20, ValueType::Delete, b"".as_slice()),
        ];

        let bottom = KeyMergeProcessor {
            output_level: 6,
            is_bottommost: true,
            snapshots: &snaps,
            range_tombstones: &rt,
            merge_operator: None,
            compaction_filter: None,
            point_reader: None,
        };
        let out_b = bottom.process_user_key(b"k", &versions).expect("ok");
        assert_eq!(
            decode_entries(&out_b),
            vec![(30, ValueType::Delete, Vec::new())]
        );

        let non_bottom = KeyMergeProcessor {
            is_bottommost: false,
            ..bottom
        };
        let out_nb = non_bottom.process_user_key(b"k", &versions).expect("ok");
        assert_eq!(
            decode_entries(&out_nb),
            vec![
                (30, ValueType::Delete, Vec::new()),
                (20, ValueType::Delete, Vec::new()),
            ]
        );
    }

    #[test]
    fn range_tombstone_shadows_same_stripe_points_only() {
        let rt = FragmentedRangeTombstones::from_tombstones(vec![RangeTombstone {
            start: Bytes::from_static(b"a"),
            end: Bytes::from_static(b"z"),
            sequence: 25,
        }]);
        let snaps = [20u64];
        let proc = KeyMergeProcessor {
            output_level: 1,
            is_bottommost: false,
            snapshots: &snaps,
            range_tombstones: &rt,
            merge_operator: None,
            compaction_filter: None,
            point_reader: None,
        };
        let versions = vec![
            (22, ValueType::Put, b"shadowed".as_slice()),
            (10, ValueType::Put, b"protected".as_slice()),
        ];
        let out = proc.process_user_key(b"k", &versions).expect("ok");
        assert_eq!(
            decode_entries(&out),
            vec![(10, ValueType::Put, b"protected".to_vec())]
        );
    }

    struct ConcatMergeOp;
    impl MergeOperator for ConcatMergeOp {
        fn name(&self) -> &str {
            "concat"
        }

        fn full_merge(
            &self,
            _user_key: &[u8],
            existing_value: Option<&[u8]>,
            operands: &[&[u8]],
        ) -> Result<MergeOutput> {
            let mut out = existing_value.map(|v| v.to_vec()).unwrap_or_default();
            for op in operands {
                if *op == b"NUKE" {
                    return Ok(MergeOutput::Delete);
                }
                if !out.is_empty() {
                    out.push(b',');
                }
                out.extend_from_slice(op);
            }
            Ok(MergeOutput::Put(out))
        }

        fn partial_merge(&self, _user_key: &[u8], operands: &[&[u8]]) -> Result<Option<Vec<u8>>> {
            let mut out = Vec::new();
            for (i, op) in operands.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(op);
            }
            Ok(Some(out))
        }
    }

    #[test]
    fn merge_operator_full_and_partial_merge_respect_snapshot_and_bottommost() {
        let rt = empty_rt();
        let merge_op: Arc<dyn MergeOperator> = Arc::new(ConcatMergeOp);
        let snaps = [25u64];
        let versions = vec![
            (40, ValueType::Merge, b"m2".as_slice()),
            (30, ValueType::Merge, b"m1".as_slice()),
            (20, ValueType::Merge, b"m0".as_slice()),
            (10, ValueType::Put, b"base".as_slice()),
        ];

        let non_bottom = KeyMergeProcessor {
            output_level: 1,
            is_bottommost: false,
            snapshots: &snaps,
            range_tombstones: &rt,
            merge_operator: Some(&merge_op),
            compaction_filter: None,
            point_reader: None,
        };
        let out_nb = non_bottom.process_user_key(b"k", &versions).expect("ok");
        assert_eq!(
            decode_entries(&out_nb),
            vec![
                (40, ValueType::Merge, b"m1,m2".to_vec()),
                (20, ValueType::Put, b"base,m0".to_vec()),
            ]
        );

        let bottom = KeyMergeProcessor {
            output_level: 6,
            is_bottommost: true,
            snapshots: &[],
            range_tombstones: &rt,
            merge_operator: Some(&merge_op),
            compaction_filter: None,
            point_reader: None,
        };
        let no_base = vec![
            (40, ValueType::Merge, b"m2".as_slice()),
            (30, ValueType::Merge, b"m1".as_slice()),
        ];
        let out_b = bottom.process_user_key(b"k", &no_base).expect("ok");
        assert_eq!(
            decode_entries(&out_b),
            vec![(40, ValueType::Put, b"m1,m2".to_vec())]
        );

        let nuke = vec![
            (40, ValueType::Merge, b"NUKE".as_slice()),
            (10, ValueType::Put, b"base".as_slice()),
        ];
        let out_nuke = bottom.process_user_key(b"k", &nuke).expect("ok");
        assert!(out_nuke.entries.is_empty());
    }

    struct ReaderAwareFilter;
    impl CompactionFilter for ReaderAwareFilter {
        fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
            FilterDecision::Keep
        }

        fn filter_with_reader(
            &self,
            _level: usize,
            _user_key: &[u8],
            value: &[u8],
            reader: &dyn CompactionPointReader,
        ) -> FilterDecision {
            let drop_flag = reader.get(b"drop-marker").ok().flatten().is_some();
            if drop_flag && value == b"base,m1" {
                FilterDecision::Remove
            } else {
                FilterDecision::Keep
            }
        }
    }

    struct StubPointReader;
    impl CompactionPointReader for StubPointReader {
        fn get(&self, user_key: &[u8]) -> Result<Option<Vec<u8>>> {
            if user_key == b"drop-marker" {
                Ok(Some(b"yes".to_vec()))
            } else {
                Ok(None)
            }
        }
    }

    #[test]
    fn merge_then_filter_and_anti_zombie_tombstone() {
        let rt = empty_rt();
        let merge_op: Arc<dyn MergeOperator> = Arc::new(ConcatMergeOp);
        let filter: Arc<dyn CompactionFilter> = Arc::new(ReaderAwareFilter);
        let reader: Arc<dyn CompactionPointReader> = Arc::new(StubPointReader);
        let versions = vec![
            (30, ValueType::Merge, b"m1".as_slice()),
            (10, ValueType::Put, b"base".as_slice()),
        ];

        let non_bottom = KeyMergeProcessor {
            output_level: 1,
            is_bottommost: false,
            snapshots: &[],
            range_tombstones: &rt,
            merge_operator: Some(&merge_op),
            compaction_filter: Some(&filter),
            point_reader: Some(&reader),
        };
        let out_nb = non_bottom.process_user_key(b"k", &versions).expect("ok");
        assert!(out_nb.removed_latest_put);
        assert_eq!(
            decode_entries(&out_nb),
            vec![(30, ValueType::Delete, Vec::new())]
        );

        let bottom = KeyMergeProcessor {
            output_level: 6,
            is_bottommost: true,
            ..non_bottom
        };
        let out_b = bottom.process_user_key(b"k", &versions).expect("ok");
        assert!(out_b.removed_latest_put);
        assert!(out_b.entries.is_empty());
    }
}
