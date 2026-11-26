//! 无锁双水位跨 `ColumnFamily` / 跨 `DB` 写缓冲配额管理器 (`WriteBufferManager`).

use std::sync::atomic::{AtomicUsize, Ordering};

/// 全局共享或单实例写缓冲内存配额管理器.
#[derive(Debug)]
pub struct WriteBufferManager {
    buffer_size: usize,
    mutable_limit: usize,
    allow_stall: bool,
    memory_usage: AtomicUsize,
    mutable_memtable_usage: AtomicUsize,
}

impl WriteBufferManager {
    /// 创建写缓冲配额管理器 (`buffer_size == 0` 表示禁用配额限制).
    pub fn new(buffer_size: usize, allow_stall: bool) -> Self {
        let mutable_limit = buffer_size.saturating_mul(7) / 8;
        Self {
            buffer_size,
            mutable_limit,
            allow_stall,
            memory_usage: AtomicUsize::new(0),
            mutable_memtable_usage: AtomicUsize::new(0),
        }
    }

    pub fn enabled(&self) -> bool {
        self.buffer_size > 0
    }

    pub fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    pub fn mutable_limit(&self) -> usize {
        self.mutable_limit
    }

    pub fn memory_usage(&self) -> usize {
        self.memory_usage.load(Ordering::Relaxed)
    }

    pub fn mutable_memtable_usage(&self) -> usize {
        self.mutable_memtable_usage.load(Ordering::Relaxed)
    }

    /// 新写入分配内存: 同时计入 `memory_usage` 与 `mutable_memtable_usage`.
    pub fn reserve_mem(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        self.memory_usage.fetch_add(bytes, Ordering::Relaxed);
        self.mutable_memtable_usage
            .fetch_add(bytes, Ordering::Relaxed);
    }

    /// 冻结 `MemTable` 为不可变视图: 仅饱和扣减 `mutable_memtable_usage`.
    pub fn schedule_free_mem(&self, bytes: usize) {
        saturating_sub(&self.mutable_memtable_usage, bytes);
    }

    /// Flush 完成回收内存表: 饱和扣减 `memory_usage`.
    pub fn free_mem(&self, bytes: usize) {
        saturating_sub(&self.memory_usage, bytes);
    }

    /// 是否达到主动触发 Flush 的水位.
    pub fn should_flush(&self) -> bool {
        if !self.enabled() {
            return false;
        }
        self.mutable_memtable_usage() >= self.mutable_limit
            || self.memory_usage() >= self.buffer_size
    }

    /// 是否达到阻塞前台写入的背压水位.
    pub fn should_stall(&self) -> bool {
        self.enabled() && self.allow_stall && self.memory_usage() >= self.buffer_size
    }
}

fn saturating_sub(target: &AtomicUsize, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let mut cur = target.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(bytes);
        match target.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn write_buffer_manager_three_phase_and_thresholds() {
        let mgr = WriteBufferManager::new(1000, true);
        assert!(mgr.enabled());
        assert_eq!(mgr.mutable_limit(), 875);
        assert!(!mgr.should_flush());
        assert!(!mgr.should_stall());

        mgr.reserve_mem(880);
        assert!(mgr.should_flush());
        assert!(!mgr.should_stall());

        mgr.schedule_free_mem(880);
        assert_eq!(mgr.mutable_memtable_usage(), 0);
        assert_eq!(mgr.memory_usage(), 880);
        assert!(!mgr.should_flush());

        mgr.reserve_mem(120);
        assert!(mgr.should_flush());
        assert!(mgr.should_stall());

        mgr.schedule_free_mem(120);
        mgr.free_mem(2000); // 饱和扣减不发生下溢
        assert_eq!(mgr.memory_usage(), 0);
        assert_eq!(mgr.mutable_memtable_usage(), 0);
    }

    #[test]
    fn write_buffer_manager_concurrent_conservation() {
        let mgr = Arc::new(WriteBufferManager::new(1024 * 1024, false));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let m = Arc::clone(&mgr);
                thread::spawn(move || {
                    for _ in 0..500 {
                        m.reserve_mem(64);
                        m.schedule_free_mem(64);
                        m.free_mem(64);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(mgr.memory_usage(), 0);
        assert_eq!(mgr.mutable_memtable_usage(), 0);
    }
}
