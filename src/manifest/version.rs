//! 多 `ColumnFamily` 不可变层级版本模型 (`FileMetaData`, `Version`, `ColumnFamilyMeta`).

use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use crate::common::{Error, Result, SequenceNumber, extract_user_key};

/// 内置默认列族 ID (`0`, 不可删除).
pub const DEFAULT_CF_ID: u32 = 0;

/// 内置默认列族名称.
pub const DEFAULT_CF_NAME: &str = "default";

/// 单个 `SSTable` 文件元数据快照.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMetaData {
    pub file_number: u64,
    pub file_size: u64,
    pub smallest_key: Bytes,
    pub largest_key: Bytes,
    pub num_entries: u64,
    pub num_deletions: u64,
    pub num_range_deletions: u64,
    pub num_merge_operands: u64,
    pub creation_time_secs: u64,
    pub global_seqno: SequenceNumber,
    pub has_range_tombstones: bool,
}

impl FileMetaData {
    /// 返回剥离 8B 内部编码后缀的最小 `UserKey`.
    pub fn smallest_user_key(&self) -> &[u8] {
        extract_user_key(self.smallest_key.as_ref())
    }

    /// 返回剥离 8B 内部编码后缀的最大 `UserKey`.
    pub fn largest_user_key(&self) -> &[u8] {
        extract_user_key(self.largest_key.as_ref())
    }

    /// 计算墓碑占比 `(num_deletions + num_range_deletions) / num_entries`.
    pub fn tombstone_ratio(&self) -> f64 {
        if self.num_entries == 0 {
            return 0.0;
        }
        let tombstones = self.num_deletions.saturating_add(self.num_range_deletions);
        (tombstones as f64 / self.num_entries as f64).min(1.0)
    }
}

/// 单个 `ColumnFamily` 在某一时刻的不可变层级文件视图.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    levels: Vec<Vec<Arc<FileMetaData>>>,
}

impl Version {
    pub fn new(max_levels: usize) -> Self {
        Self {
            levels: vec![Vec::new(); max_levels],
        }
    }

    pub fn max_levels(&self) -> usize {
        self.levels.len()
    }

    pub fn level(&self, level: usize) -> &[Arc<FileMetaData>] {
        self.levels.get(level).map(Vec::as_slice).unwrap_or(&[])
    }

    /// 基于当前版本应用文件增删并维持层排序不变量 (未变更文件零拷贝共享 `Arc`).
    pub fn apply_edits(
        &self,
        adds: &[(usize, Arc<FileMetaData>)],
        deletes: &[(usize, u64)],
    ) -> Result<Self> {
        let mut next = self.clone();
        let mut del_sets: Vec<HashSet<u64>> = vec![HashSet::new(); next.levels.len()];
        for &(level, file_num) in deletes {
            if level >= next.levels.len() {
                return Err(Error::InvalidArgument(format!(
                    "delete level {level} >= max_levels {}",
                    next.levels.len()
                )));
            }
            del_sets[level].insert(file_num);
        }

        for (level_idx, level_files) in next.levels.iter_mut().enumerate() {
            if !del_sets[level_idx].is_empty() {
                level_files.retain(|f| !del_sets[level_idx].contains(&f.file_number));
            }
        }

        let mut touched = vec![false; next.levels.len()];
        for (level, meta) in adds {
            if *level >= next.levels.len() {
                return Err(Error::InvalidArgument(format!(
                    "add level {level} >= max_levels {}",
                    next.levels.len()
                )));
            }
            next.levels[*level].push(Arc::clone(meta));
            touched[*level] = true;
        }

        for (level_idx, &changed) in touched.iter().enumerate() {
            if changed {
                sort_level(level_idx, &mut next.levels[level_idx]);
            }
        }

        Ok(next)
    }

    pub fn num_files(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    pub fn total_size(&self) -> u64 {
        self.levels
            .iter()
            .flat_map(|l| l.iter())
            .map(|f| f.file_size)
            .sum()
    }

    pub fn contains_file(&self, file_number: u64) -> bool {
        self.levels
            .iter()
            .any(|l| l.iter().any(|f| f.file_number == file_number))
    }
}

fn sort_level(level_idx: usize, files: &mut [Arc<FileMetaData>]) {
    if level_idx == 0 {
        // L0 按 file_number 降序排列 (最新文件在前).
        files.sort_by_key(|a| std::cmp::Reverse(a.file_number));
    } else {
        // L1+ 按 smallest_user_key 升序排列 (同起点以 largest_user_key 决胜).
        files.sort_by(|a, b| {
            a.smallest_user_key()
                .cmp(b.smallest_user_key())
                .then_with(|| a.largest_user_key().cmp(b.largest_user_key()))
        });
    }
}

/// 单个 `ColumnFamily` 元数据快照.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnFamilyMeta {
    pub id: u32,
    pub name: String,
    pub max_levels: usize,
    pub log_number: u64,
    pub flushed_seq: SequenceNumber,
    pub dropped: bool,
    pub version: Arc<Version>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{ValueType, encode_internal_key};

    fn make_file(num: u64, min_k: &[u8], max_k: &[u8], entries: u64, dels: u64) -> FileMetaData {
        FileMetaData {
            file_number: num,
            file_size: 1024,
            smallest_key: Bytes::from(encode_internal_key(min_k, 10, ValueType::Put)),
            largest_key: Bytes::from(encode_internal_key(max_k, 10, ValueType::Put)),
            num_entries: entries,
            num_deletions: dels,
            num_range_deletions: 0,
            num_merge_operands: 0,
            creation_time_secs: 0,
            global_seqno: 0,
            has_range_tombstones: false,
        }
    }

    #[test]
    fn file_meta_tombstone_ratio_and_user_keys() {
        let empty = make_file(1, b"a", b"z", 0, 0);
        assert_eq!(empty.tombstone_ratio(), 0.0);
        assert_eq!(empty.smallest_user_key(), b"a");
        assert_eq!(empty.largest_user_key(), b"z");

        let mut f = make_file(2, b"k1", b"k9", 100, 20);
        f.num_range_deletions = 5;
        assert!((f.tombstone_ratio() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn version_maintains_level_ordering_and_rejects_bad_level() {
        let v0 = Version::new(4);
        let adds = vec![
            (0, Arc::new(make_file(1, b"a", b"c", 10, 0))),
            (0, Arc::new(make_file(5, b"b", b"d", 10, 0))),
            (0, Arc::new(make_file(3, b"a", b"z", 10, 0))),
            (1, Arc::new(make_file(10, b"m", b"p", 10, 0))),
            (1, Arc::new(make_file(11, b"a", b"d", 10, 0))),
            (1, Arc::new(make_file(12, b"z", b"zz", 10, 0))),
        ];
        let v1 = v0.apply_edits(&adds, &[]).unwrap();

        let l0_nums: Vec<u64> = v1.level(0).iter().map(|f| f.file_number).collect();
        assert_eq!(l0_nums, vec![5, 3, 1]);

        let l1_starts: Vec<&[u8]> = v1.level(1).iter().map(|f| f.smallest_user_key()).collect();
        assert_eq!(l1_starts, vec![b"a".as_slice(), b"m", b"z"]);

        let v2 = v1.apply_edits(&[], &[(0, 3), (1, 11)]).unwrap();
        assert_eq!(v2.num_files(), 4);
        assert!(!v2.contains_file(3));
        assert!(v2.contains_file(5));

        assert!(matches!(
            v2.apply_edits(&[(4, Arc::new(make_file(99, b"a", b"b", 1, 0)))], &[]),
            Err(Error::InvalidArgument(_))
        ));
    }
}
