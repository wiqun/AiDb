//! 顺序迭代自适应前向预读窗口与已批量读取块缓冲.

use std::collections::VecDeque;

use bytes::Bytes;

pub(crate) const INITIAL_READAHEAD_SIZE: usize = 8 * 1024;
pub(crate) const MAX_READAHEAD_SIZE: usize = 256 * 1024;
pub(crate) const READAHEAD_TRIGGER_COUNT: u8 = 2;

/// 顺序迭代自适应前向预读窗口 (已按块收集的物理字节缓冲).
pub(crate) struct SeqReadahead {
    pub(crate) prefetched: VecDeque<(u64, usize, Bytes)>,
    pub(crate) expected_next_offset: u64,
    pub(crate) seq_misses: u8,
    pub(crate) readahead_size: usize,
}

impl SeqReadahead {
    pub(crate) fn new() -> Self {
        Self {
            prefetched: VecDeque::new(),
            expected_next_offset: u64::MAX,
            seq_misses: 0,
            readahead_size: INITIAL_READAHEAD_SIZE,
        }
    }

    #[inline]
    pub(crate) fn on_non_sequential(&mut self) {
        self.seq_misses = 0;
        self.readahead_size = INITIAL_READAHEAD_SIZE;
        self.prefetched.clear();
    }

    pub(crate) fn clear_prefetched(&mut self) {
        self.prefetched.clear();
    }

    pub(crate) fn store_prefetched(&mut self, offset: u64, total_len: usize, raw: Bytes) {
        self.prefetched.push_back((offset, total_len, raw));
    }

    #[inline]
    pub(crate) fn take_prefetched(&mut self, offset: u64, total_len: usize) -> Option<Bytes> {
        while let Some(&(front_off, front_len, _)) = self.prefetched.front() {
            let Some(front_end) = front_off.checked_add(front_len as u64) else {
                break;
            };
            if front_end <= offset {
                self.prefetched.pop_front();
                continue;
            }
            if front_off == offset && front_len == total_len {
                return self.prefetched.pop_front().map(|(_, _, raw)| raw);
            }
            if front_off > offset {
                return None;
            }
            break;
        }
        None
    }
}
