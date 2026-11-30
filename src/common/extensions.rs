//! 扩展回调 Trait (`MergeOperator`, `CompactionFilter`, `CompactionRemovalListener`) 与统一内部迭代器.

use crate::common::error::Result;

/// 内部统一有序迭代器.
pub trait InternalIterator {
    fn valid(&self) -> bool;
    fn seek_to_first(&mut self);
    fn seek_to_last(&mut self);
    fn seek(&mut self, target: &[u8]);
    fn seek_for_prev(&mut self, target: &[u8]);
    fn next(&mut self);
    fn prev(&mut self);
    fn key(&self) -> &[u8];
    fn value(&self) -> &[u8];
    fn status(&self) -> Result<()>;
}

/// `MergeOperator` 折叠输出类型.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutput {
    Put(Vec<u8>),
    Delete,
}

/// 盲写合并算子 (`operands` 按写入时间从旧到新排列).
pub trait MergeOperator: Send + Sync {
    fn name(&self) -> &str;

    fn full_merge(
        &self,
        user_key: &[u8],
        existing_value: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput>;

    fn partial_merge(&self, _user_key: &[u8], _operands: &[&[u8]]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

/// `CompactionFilter` 过滤决策.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterDecision {
    Keep,
    Remove,
}

/// 压实期按最新可见版本点查 `user_key` 的只读句柄 (不计入前台 `Get` 指标).
pub trait CompactionPointReader: Send + Sync {
    fn get(&self, user_key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// 按 `cf_id` 跨列族点查最新可见版本 (不计入前台 `Get` 指标).
    fn get_cf(&self, _cf_id: u32, _user_key: &[u8]) -> Result<Option<Vec<u8>>> {
        Err(crate::common::error::Error::InvalidArgument(
            "CompactionPointReader::get_cf is not supported by this reader".into(),
        ))
    }
}

/// 压实过滤器 (`user_key` 不含 8B 内部编码后缀; 严禁写入引擎或 panic).
pub trait CompactionFilter: Send + Sync {
    fn filter(&self, level: usize, user_key: &[u8], value: &[u8]) -> FilterDecision;

    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        _reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        self.filter(level, user_key, value)
    }
}

/// `SuperVersion` 原子安装后对被过滤器丢弃的最新 `Put` 键触发的后置监听器.
pub trait CompactionRemovalListener: Send + Sync {
    fn on_latest_put_removed(&self, cf_id: u32, user_key: &[u8]);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AddOperator;
    impl MergeOperator for AddOperator {
        fn name(&self) -> &str {
            "add"
        }

        fn full_merge(
            &self,
            _user_key: &[u8],
            existing_value: Option<&[u8]>,
            operands: &[&[u8]],
        ) -> Result<MergeOutput> {
            let mut acc = existing_value.and_then(|v| v.first().copied()).unwrap_or(0);
            for op in operands {
                if let Some(&delta) = op.first() {
                    acc = acc.wrapping_add(delta);
                }
            }
            if acc == 0 {
                Ok(MergeOutput::Delete)
            } else {
                Ok(MergeOutput::Put(vec![acc]))
            }
        }
    }

    struct OddFilter;
    impl CompactionFilter for OddFilter {
        fn filter(&self, _level: usize, _user_key: &[u8], value: &[u8]) -> FilterDecision {
            if value.first().is_some_and(|v| v % 2 == 1) {
                FilterDecision::Remove
            } else {
                FilterDecision::Keep
            }
        }
    }

    struct DummyReader;
    impl CompactionPointReader for DummyReader {
        fn get(&self, _user_key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn merge_operator_and_filter_defaults() {
        let op = AddOperator;
        assert_eq!(op.partial_merge(b"k", &[&[1], &[2]]).unwrap(), None);
        assert_eq!(
            op.full_merge(b"k", Some(&[10]), &[&[1], &[2]]).unwrap(),
            MergeOutput::Put(vec![13])
        );
        assert_eq!(
            op.full_merge(b"k", None, &[&[0]]).unwrap(),
            MergeOutput::Delete
        );

        let filter = OddFilter;
        let reader = DummyReader;
        assert_eq!(
            filter.filter_with_reader(1, b"k", &[3], &reader),
            FilterDecision::Remove
        );
        assert_eq!(
            filter.filter_with_reader(1, b"k", &[4], &reader),
            FilterDecision::Keep
        );
        assert!(matches!(
            reader.get_cf(0, b"k"),
            Err(crate::common::error::Error::InvalidArgument(_))
        ));
    }
}
