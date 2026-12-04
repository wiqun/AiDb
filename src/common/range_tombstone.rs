//! 范围删除墓碑与扫描线规范化片段索引.

use std::collections::BTreeMap;

use bytes::Bytes;

use crate::common::key::SequenceNumber;

/// 半开区间 `[start, end)` 是否覆盖 `user_key`.
#[inline]
pub fn range_covers(start: &[u8], end: &[u8], user_key: &[u8]) -> bool {
    start <= user_key && user_key < end
}

/// 半开区间 `[start, end)` 是否与查询区间 `[lo, hi)` 相交 (`None` 表示无界).
#[inline]
pub fn range_overlaps(start: &[u8], end: &[u8], lo: Option<&[u8]>, hi: Option<&[u8]>) -> bool {
    hi.is_none_or(|h| start < h) && lo.is_none_or(|l| end > l)
}

/// 原始范围删除墓碑记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeTombstone {
    pub start: Bytes,
    pub end: Bytes,
    pub sequence: SequenceNumber,
}

/// 互不重叠的规范化范围墓碑片段.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TombstoneFragment {
    pub start: Bytes,
    pub end: Bytes,
    /// 覆盖该片段的所有墓碑序列号 (严格降序且去重).
    pub seqs: Vec<SequenceNumber>,
}

/// 按 `start` 升序排列的互不重叠范围墓碑片段集合, 支持 O(log F) 二分点查.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FragmentedRangeTombstones {
    fragments: Vec<TombstoneFragment>,
}

impl FragmentedRangeTombstones {
    /// 将任意重叠的 `RangeTombstone` 集合切分为规范化互不重叠片段.
    pub fn from_tombstones(records: impl IntoIterator<Item = RangeTombstone>) -> Self {
        Self {
            fragments: fragment_tombstones(records),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    pub fn fragments(&self) -> &[TombstoneFragment] {
        &self.fragments
    }

    /// 查找覆盖 `user_key` 且 `sequence <= max_seq` 的最大序列号.
    pub fn max_covering_seq(
        &self,
        user_key: &[u8],
        max_seq: SequenceNumber,
    ) -> Option<SequenceNumber> {
        if self.fragments.is_empty() {
            return None;
        }
        let idx = self
            .fragments
            .partition_point(|frag| frag.start.as_ref() <= user_key);
        if idx == 0 {
            return None;
        }
        let frag = &self.fragments[idx - 1];
        if user_key >= frag.end.as_ref() {
            return None;
        }
        frag.seqs.iter().copied().find(|&seq| seq <= max_seq)
    }

    /// 将片段化范围墓碑展开回原始 `RangeTombstone` 并追加到 `out`.
    pub fn append_raw_to(&self, out: &mut Vec<RangeTombstone>) {
        for frag in &self.fragments {
            for &seq in &frag.seqs {
                out.push(RangeTombstone {
                    start: frag.start.clone(),
                    end: frag.end.clone(),
                    sequence: seq,
                });
            }
        }
    }
}

struct BoundaryEvent {
    key: Bytes,
    is_start: bool,
    sequence: SequenceNumber,
}

fn fragment_tombstones(
    records: impl IntoIterator<Item = RangeTombstone>,
) -> Vec<TombstoneFragment> {
    let mut events = Vec::new();
    for rec in records {
        if rec.start.as_ref() >= rec.end.as_ref() {
            continue;
        }
        events.push(BoundaryEvent {
            key: rec.end,
            is_start: false,
            sequence: rec.sequence,
        });
        events.push(BoundaryEvent {
            key: rec.start,
            is_start: true,
            sequence: rec.sequence,
        });
    }
    events.sort_by(|a, b| a.key.cmp(&b.key).then(a.is_start.cmp(&b.is_start)));
    sweep_events(&events)
}

fn sweep_events(events: &[BoundaryEvent]) -> Vec<TombstoneFragment> {
    let mut active: BTreeMap<SequenceNumber, u32> = BTreeMap::new();
    let mut fragments = Vec::new();
    let mut prev_key: Option<Bytes> = None;
    let mut i = 0;

    while i < events.len() {
        let cur_key = events[i].key.clone();
        if let Some(start) = prev_key.as_ref()
            && start.as_ref() != cur_key.as_ref()
            && !active.is_empty()
        {
            let seqs: Vec<SequenceNumber> = active.keys().rev().copied().collect();
            fragments.push(TombstoneFragment {
                start: start.clone(),
                end: cur_key.clone(),
                seqs,
            });
        }
        while i < events.len() && events[i].key == cur_key {
            update_active(&mut active, events[i].sequence, events[i].is_start);
            i += 1;
        }
        prev_key = Some(cur_key);
    }
    fragments
}

fn update_active(active: &mut BTreeMap<SequenceNumber, u32>, seq: SequenceNumber, is_start: bool) {
    if is_start {
        *active.entry(seq).or_insert(0) += 1;
    } else if let Some(cnt) = active.get_mut(&seq) {
        if *cnt <= 1 {
            active.remove(&seq);
        } else {
            *cnt -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(start: &[u8], end: &[u8], seq: u64) -> RangeTombstone {
        RangeTombstone {
            start: Bytes::copy_from_slice(start),
            end: Bytes::copy_from_slice(end),
            sequence: seq,
        }
    }

    #[test]
    fn fragments_overlapping_and_ignores_empty() {
        let frags = FragmentedRangeTombstones::from_tombstones([
            rt(b"a", b"d", 10),
            rt(b"b", b"f", 20),
            rt(b"c", b"e", 5),
            rt(b"b", b"f", 20), // 重复 seq 应去重
            rt(b"z", b"a", 99), // 空反向区间应忽略
        ]);

        assert!(!frags.is_empty());
        assert_eq!(frags.max_covering_seq(b"a", 100), Some(10));
        assert_eq!(frags.max_covering_seq(b"b", 100), Some(20));
        assert_eq!(frags.max_covering_seq(b"c", 15), Some(10));
        assert_eq!(frags.max_covering_seq(b"c", 5), Some(5));
        assert_eq!(frags.max_covering_seq(b"d", 100), Some(20));
        assert_eq!(frags.max_covering_seq(b"f", 100), None);
        assert_eq!(frags.max_covering_seq(b"z", 100), None);

        let mut raw = Vec::new();
        frags.append_raw_to(&mut raw);
        assert!(!raw.is_empty());
        assert!(raw.iter().any(|r| r.sequence == 20));
    }

    #[test]
    fn range_helpers_match_half_open_semantics() {
        assert!(range_covers(b"b", b"d", b"b"));
        assert!(!range_covers(b"b", b"d", b"d"));
        assert!(range_overlaps(b"b", b"e", Some(b"d"), Some(b"g")));
        assert!(!range_overlaps(b"b", b"d", Some(b"d"), Some(b"g")));
        assert!(range_overlaps(b"b", b"d", None, None));
    }
}
