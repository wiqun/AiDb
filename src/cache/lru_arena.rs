//! 纯 Safe Rust 索引式 O(1) 多链双向链表 Slab (`LruArena`), 零 `unsafe`.

use std::hash::Hash;

use rustc_hash::FxHashMap;

/// 单个双向链表头尾与长度描述符.
#[derive(Debug, Default, Clone, Copy)]
pub struct LruList {
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub len: usize,
}

struct Node<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
    list_id: usize,
}

/// 支持同一分片内多条独立 LRU 链表共享索引空间的 O(1) 容器.
pub struct LruArena<K, V> {
    slots: Vec<Option<Node<K, V>>>,
    free: Vec<usize>,
    index: FxHashMap<K, usize>,
}

impl<K: Eq + Hash + Clone, V> Default for LruArena<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash + Clone, V> LruArena<K, V> {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            index: FxHashMap::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn get_index(&self, key: &K) -> Option<usize> {
        self.index.get(key).copied()
    }

    pub fn get(&self, idx: usize) -> Option<&V> {
        self.slots
            .get(idx)
            .and_then(|s| s.as_ref().map(|n| &n.value))
    }

    pub fn get_mut(&mut self, idx: usize) -> Option<&mut V> {
        self.slots
            .get_mut(idx)
            .and_then(|s| s.as_mut().map(|n| &mut n.value))
    }

    pub fn list_id_of(&self, idx: usize) -> Option<usize> {
        self.slots
            .get(idx)
            .and_then(|s| s.as_ref().map(|n| n.list_id))
    }

    pub fn prev_of(&self, idx: usize) -> Option<usize> {
        self.slots
            .get(idx)
            .and_then(|s| s.as_ref().and_then(|n| n.prev))
    }

    /// 插入新节点至指定链表头部, 返回分配的槽位索引.
    pub fn insert_front(
        &mut self,
        lists: &mut [LruList],
        list_id: usize,
        key: K,
        value: V,
    ) -> usize {
        let node = Node {
            key: key.clone(),
            value,
            prev: None,
            next: None,
            list_id,
        };
        let idx = if let Some(free_idx) = self.free.pop() {
            self.slots[free_idx] = Some(node);
            free_idx
        } else {
            let new_idx = self.slots.len();
            self.slots.push(Some(node));
            new_idx
        };
        self.index.insert(key, idx);
        self.attach_front(lists, list_id, idx);
        idx
    }

    /// 将已有节点移动至目标链表头部 (支持跨链迁移).
    pub fn move_to_front(&mut self, lists: &mut [LruList], idx: usize, target_list_id: usize) {
        let Some(Some(node)) = self.slots.get(idx) else {
            return;
        };
        let old_list_id = node.list_id;
        if old_list_id == target_list_id && lists[target_list_id].head == Some(idx) {
            return;
        }
        self.detach(lists, idx);
        if let Some(Some(node)) = self.slots.get_mut(idx) {
            node.list_id = target_list_id;
        }
        self.attach_front(lists, target_list_id, idx);
    }

    /// 摘除并释放节点, 返回其键值对.
    pub fn remove(&mut self, lists: &mut [LruList], idx: usize) -> Option<(K, V)> {
        self.slots.get(idx).and_then(|s| s.as_ref())?;
        self.detach(lists, idx);
        let node = self.slots[idx].take()?;
        self.index.remove(&node.key);
        self.free.push(idx);
        Some((node.key, node.value))
    }

    fn attach_front(&mut self, lists: &mut [LruList], list_id: usize, idx: usize) {
        let old_head = lists[list_id].head;
        if let Some(Some(node)) = self.slots.get_mut(idx) {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head
            && let Some(Some(head_node)) = self.slots.get_mut(h)
        {
            head_node.prev = Some(idx);
        }
        lists[list_id].head = Some(idx);
        if lists[list_id].tail.is_none() {
            lists[list_id].tail = Some(idx);
        }
        lists[list_id].len += 1;
    }

    fn detach(&mut self, lists: &mut [LruList], idx: usize) {
        let Some(Some(node)) = self.slots.get(idx) else {
            return;
        };
        let list_id = node.list_id;
        let prev = node.prev;
        let next = node.next;

        match prev {
            Some(p) => {
                if let Some(Some(pn)) = self.slots.get_mut(p) {
                    pn.next = next;
                }
            }
            None => lists[list_id].head = next,
        }
        match next {
            Some(n) => {
                if let Some(Some(nn)) = self.slots.get_mut(n) {
                    nn.prev = prev;
                }
            }
            None => lists[list_id].tail = prev,
        }
        if let Some(Some(node)) = self.slots.get_mut(idx) {
            node.prev = None;
            node.next = None;
        }
        lists[list_id].len = lists[list_id].len.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_multi_list_move_and_slot_reuse() {
        let mut lists = [LruList::default(); 2];
        let mut arena = LruArena::new();

        let i1 = arena.insert_front(&mut lists, 0, 1u64, "a");
        let i2 = arena.insert_front(&mut lists, 0, 2u64, "b");
        assert_eq!(lists[0].len, 2);
        assert_eq!(lists[0].head, Some(i2));
        assert_eq!(lists[0].tail, Some(i1));

        arena.move_to_front(&mut lists, i1, 1);
        assert_eq!(lists[0].len, 1);
        assert_eq!(lists[1].len, 1);
        assert_eq!(lists[1].head, Some(i1));

        assert_eq!(arena.remove(&mut lists, i1), Some((1, "a")));
        assert_eq!(arena.len(), 1);
        let i3 = arena.insert_front(&mut lists, 0, 3u64, "c");
        assert_eq!(i3, i1); // 复用释放的槽位
        assert_eq!(arena.get(i3), Some(&"c"));
    }
}
