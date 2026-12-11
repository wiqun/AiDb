//! 非重叠层串联迭代器 (`LevelConcatIterator`) 与多路归并迭代器 (`MergingIterator`).

use std::cmp::Ordering;
use std::sync::Arc;

use crate::common::{
    Error, InternalIterator, MAX_SEQUENCE, ReadOptions, Result, ValueType, compare_internal_key,
    encode_internal_key_buffered, extract_user_key,
};
use crate::manifest::FileMetaData;
use crate::sstable::{SSTableIterator, SstTableOpener};

/// 沿互不重叠且按 `smallest_user_key` 升序排列的 `L1+` SST 文件延迟打开并双向遍历.
pub struct LevelConcatIterator {
    files: Vec<Arc<FileMetaData>>,
    opener: SstTableOpener,
    read_opts: ReadOptions,
    file_idx: usize,
    current_iter: Option<SSTableIterator>,
    err: Option<Error>,
}

impl LevelConcatIterator {
    pub fn new(
        files: Vec<Arc<FileMetaData>>,
        opener: SstTableOpener,
        read_opts: ReadOptions,
    ) -> Self {
        let len = files.len();
        Self {
            files,
            opener,
            read_opts,
            file_idx: len,
            current_iter: None,
            err: None,
        }
    }

    fn invalidate(&mut self) {
        self.file_idx = self.files.len();
        self.current_iter = None;
    }

    fn open_file_at(&mut self, idx: usize) -> bool {
        if idx >= self.files.len() {
            self.invalidate();
            return false;
        }
        if self.file_idx == idx
            && self
                .current_iter
                .as_ref()
                .is_some_and(|it| it.status().is_ok())
        {
            return true;
        }
        let meta = &self.files[idx];
        match self.opener.open(meta.file_number, meta.global_seqno) {
            Ok(reader) => {
                self.file_idx = idx;
                self.current_iter = Some(reader.iter(self.read_opts.clone()));
                true
            }
            Err(e) => {
                self.err = Some(e);
                self.invalidate();
                false
            }
        }
    }

    fn skip_forward(&mut self) {
        while self.file_idx < self.files.len() {
            if let Some(it) = &self.current_iter {
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            let next_idx = self.file_idx + 1;
            if !self.open_file_at(next_idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek_to_first();
            }
        }
    }

    fn skip_backward(&mut self) {
        while self.file_idx < self.files.len() {
            if let Some(it) = &self.current_iter {
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            if self.file_idx == 0 {
                self.invalidate();
                return;
            }
            let prev_idx = self.file_idx - 1;
            if !self.open_file_at(prev_idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek_to_last();
            }
        }
    }
}

impl InternalIterator for LevelConcatIterator {
    fn valid(&self) -> bool {
        self.err.is_none()
            && self
                .current_iter
                .as_ref()
                .is_some_and(InternalIterator::valid)
    }

    fn seek_to_first(&mut self) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        if self.open_file_at(0)
            && let Some(it) = &mut self.current_iter
        {
            it.seek_to_first();
        }
        self.skip_forward();
    }

    fn seek_to_last(&mut self) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        let last = self.files.len() - 1;
        if self.open_file_at(last)
            && let Some(it) = &mut self.current_iter
        {
            it.seek_to_last();
        }
        self.skip_backward();
    }

    fn seek(&mut self, target: &[u8]) {
        self.err = None;
        if self.files.is_empty() {
            self.invalidate();
            return;
        }
        let target_user = extract_user_key(target);
        let mut idx = self
            .files
            .partition_point(|f| f.largest_user_key() < target_user);
        while idx < self.files.len() {
            if !self.open_file_at(idx) {
                return;
            }
            if let Some(it) = &mut self.current_iter {
                it.seek(target);
                if it.valid() {
                    return;
                }
                if let Err(e) = it.status() {
                    self.err = Some(e);
                    self.invalidate();
                    return;
                }
            }
            idx += 1;
        }
        self.invalidate();
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.seek(target);
        if !self.valid() {
            if self.err.is_none() {
                self.seek_to_last();
            }
        } else if compare_internal_key(self.key(), target) == Ordering::Greater {
            self.prev();
        }
    }

    fn next(&mut self) {
        if !self.valid() {
            return;
        }
        if let Some(it) = &mut self.current_iter {
            it.next();
        }
        self.skip_forward();
    }

    fn prev(&mut self) {
        if !self.valid() {
            return;
        }
        if let Some(it) = &mut self.current_iter {
            it.prev();
        }
        self.skip_backward();
    }

    fn key(&self) -> &[u8] {
        self.current_iter
            .as_ref()
            .map_or(&[], InternalIterator::key)
    }

    fn value(&self) -> &[u8] {
        self.current_iter
            .as_ref()
            .map_or(&[], InternalIterator::value)
    }

    fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(e.clone_error());
        }
        if let Some(it) = &self.current_iter {
            it.status()?;
        }
        Ok(())
    }
}

const HEAP_THRESHOLD: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Reverse,
}

/// 聚合多路 `InternalIterator` 按 `compare_internal_key` 有序输出.
pub struct MergingIterator {
    children: Vec<Box<dyn InternalIterator>>,
    heap: Vec<usize>,
    current_idx: Option<usize>,
    direction: Direction,
    err: Option<Error>,
}

impl MergingIterator {
    pub fn new(children: Vec<Box<dyn InternalIterator>>) -> Self {
        let cap = if children.len() > HEAP_THRESHOLD {
            children.len()
        } else {
            0
        };
        Self {
            children,
            heap: Vec::with_capacity(cap),
            current_idx: None,
            direction: Direction::Forward,
            err: None,
        }
    }

    #[inline]
    fn use_heap(&self) -> bool {
        self.children.len() > HEAP_THRESHOLD
    }

    #[inline]
    fn heap_is_better(&self, a: usize, b: usize, is_min: bool) -> bool {
        let ord = compare_internal_key(self.children[a].key(), self.children[b].key());
        if is_min {
            ord == Ordering::Less
        } else {
            ord == Ordering::Greater
        }
    }

    fn sift_down(&mut self, mut pos: usize, is_min: bool) {
        let len = self.heap.len();
        loop {
            let left = pos * 2 + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let best =
                if right < len && self.heap_is_better(self.heap[right], self.heap[left], is_min) {
                    right
                } else {
                    left
                };
            if self.heap_is_better(self.heap[best], self.heap[pos], is_min) {
                self.heap.swap(pos, best);
                pos = best;
            } else {
                break;
            }
        }
    }

    fn rebuild_heap(&mut self, is_min: bool) {
        self.heap.clear();
        for (idx, child) in self.children.iter().enumerate() {
            if !child.valid() {
                if let Err(e) = child.status() {
                    self.err = Some(e);
                    self.heap.clear();
                    self.current_idx = None;
                    return;
                }
                continue;
            }
            self.heap.push(idx);
        }
        let len = self.heap.len();
        for i in (0..len / 2).rev() {
            self.sift_down(i, is_min);
        }
        self.current_idx = self.heap.first().copied();
    }

    fn step_heap_top(&mut self, is_min: bool) {
        let Some(&top_idx) = self.heap.first() else {
            self.current_idx = None;
            return;
        };
        if self.children[top_idx].valid() {
            self.sift_down(0, is_min);
        } else {
            if let Err(e) = self.children[top_idx].status() {
                self.err = Some(e);
                self.heap.clear();
                self.current_idx = None;
                return;
            }
            self.heap.swap_remove(0);
            if !self.heap.is_empty() {
                self.sift_down(0, is_min);
            }
        }
        self.current_idx = self.heap.first().copied();
    }

    fn finish_init(&mut self, is_min: bool) {
        if self.use_heap() {
            self.rebuild_heap(is_min);
        } else if is_min {
            self.find_smallest();
        } else {
            self.find_largest();
        }
    }

    fn find_smallest(&mut self) {
        let mut best: Option<usize> = None;
        for (idx, child) in self.children.iter().enumerate() {
            if !child.valid() {
                if let Err(e) = child.status() {
                    self.err = Some(e);
                    self.current_idx = None;
                    return;
                }
                continue;
            }
            if let Some(b) = best {
                if compare_internal_key(child.key(), self.children[b].key()) == Ordering::Less {
                    best = Some(idx);
                }
            } else {
                best = Some(idx);
            }
        }
        self.current_idx = best;
    }

    fn find_largest(&mut self) {
        let mut best: Option<usize> = None;
        for (idx, child) in self.children.iter().enumerate() {
            if !child.valid() {
                if let Err(e) = child.status() {
                    self.err = Some(e);
                    self.current_idx = None;
                    return;
                }
                continue;
            }
            if let Some(b) = best {
                if compare_internal_key(child.key(), self.children[b].key()) == Ordering::Greater {
                    best = Some(idx);
                }
            } else {
                best = Some(idx);
            }
        }
        self.current_idx = best;
    }

    fn finish_single_child(&mut self) {
        let child = &self.children[0];
        if child.valid() {
            self.current_idx = Some(0);
        } else {
            self.current_idx = None;
            if let Err(e) = child.status() {
                self.err = Some(e);
            }
        }
    }

    fn reposition_others_for_forward(&mut self, cur_idx: usize, cur_key: &[u8]) {
        for (idx, child) in self.children.iter_mut().enumerate() {
            if idx == cur_idx {
                continue;
            }
            child.seek(cur_key);
            if child.valid() && compare_internal_key(child.key(), cur_key) == Ordering::Equal {
                child.next();
            }
        }
    }

    fn reposition_others_for_reverse(&mut self, cur_idx: usize, cur_key: &[u8]) {
        for (idx, child) in self.children.iter_mut().enumerate() {
            if idx == cur_idx {
                continue;
            }
            child.seek(cur_key);
            if child.valid() {
                child.prev();
            } else {
                child.seek_to_last();
            }
        }
    }
}

impl InternalIterator for MergingIterator {
    fn valid(&self) -> bool {
        self.err.is_none() && self.current_idx.is_some()
    }

    fn seek_to_first(&mut self) {
        self.err = None;
        self.direction = Direction::Forward;
        if self.children.len() == 1 {
            self.children[0].seek_to_first();
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_to_first();
        }
        self.finish_init(true);
    }

    fn seek_to_last(&mut self) {
        self.err = None;
        self.direction = Direction::Reverse;
        if self.children.len() == 1 {
            self.children[0].seek_to_last();
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_to_last();
        }
        self.finish_init(false);
    }

    fn seek(&mut self, target: &[u8]) {
        self.err = None;
        self.direction = Direction::Forward;
        if self.children.len() == 1 {
            self.children[0].seek(target);
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek(target);
        }
        self.finish_init(true);
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.err = None;
        self.direction = Direction::Reverse;
        if self.children.len() == 1 {
            self.children[0].seek_for_prev(target);
            self.finish_single_child();
            return;
        }
        for child in &mut self.children {
            child.seek_for_prev(target);
        }
        self.finish_init(false);
    }

    fn next(&mut self) {
        let Some(cur_idx) = self.current_idx else {
            return;
        };
        if self.children.len() == 1 {
            self.direction = Direction::Forward;
            self.children[0].next();
            self.finish_single_child();
            return;
        }
        if self.direction != Direction::Forward {
            let cur_key = self.children[cur_idx].key().to_vec();
            self.reposition_others_for_forward(cur_idx, &cur_key);
            self.direction = Direction::Forward;
            self.children[cur_idx].next();
            self.finish_init(true);
            return;
        }
        self.children[cur_idx].next();
        if self.use_heap() {
            self.step_heap_top(true);
        } else {
            self.find_smallest();
        }
    }

    fn prev(&mut self) {
        let Some(cur_idx) = self.current_idx else {
            return;
        };
        if self.children.len() == 1 {
            self.direction = Direction::Reverse;
            self.children[0].prev();
            self.finish_single_child();
            return;
        }
        if self.direction != Direction::Reverse {
            let cur_key = self.children[cur_idx].key().to_vec();
            self.reposition_others_for_reverse(cur_idx, &cur_key);
            self.direction = Direction::Reverse;
            self.children[cur_idx].prev();
            self.finish_init(false);
            return;
        }
        self.children[cur_idx].prev();
        if self.use_heap() {
            self.step_heap_top(false);
        } else {
            self.find_largest();
        }
    }

    fn key(&self) -> &[u8] {
        self.current_idx.map_or(&[], |idx| self.children[idx].key())
    }

    fn value(&self) -> &[u8] {
        self.current_idx
            .map_or(&[], |idx| self.children[idx].value())
    }

    fn status(&self) -> Result<()> {
        if let Some(e) = &self.err {
            return Err(e.clone_error());
        }
        for child in &self.children {
            child.status()?;
        }
        Ok(())
    }
}

/// 生成用于 seek `user_key` 起始位置的最小 `InternalKey` (`seq = MAX_SEQUENCE`).
pub(crate) fn seek_user_key_start<F, R>(user_key: &[u8], f: F) -> R
where
    F: FnOnce(&[u8]) -> R,
{
    encode_internal_key_buffered(user_key, MAX_SEQUENCE, ValueType::Put, f)
}

#[cfg(test)]
#[path = "merging_iter_tests.rs"]
mod tests;
