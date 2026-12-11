//! 四维梯度 `WriteStall` 背压控制器与平滑令牌桶流控.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result, Statistics, WriteStallKind};

/// 某次写请求评估出的背压快照输入.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StallPressure {
    pub imm_mem_full: bool,
    pub write_buffer_full: bool,
    pub l0_count: usize,
    pub l0_slowdown_trigger: usize,
    pub l0_stop_trigger: usize,
    pub pending_compaction_bytes: u64,
    pub soft_pending_limit: u64,
    pub hard_pending_limit: u64,
}

/// 四维压力评估结论.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallDecision {
    None,
    Delay(WriteStallKind),
    Stop(WriteStallKind),
}

impl StallDecision {
    #[inline]
    fn severity_rank(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Delay(WriteStallKind::PendingCompactionBytes) => 1,
            Self::Delay(WriteStallKind::L0Files) => 2,
            Self::Delay(WriteStallKind::WriteBufferManager) => 3,
            Self::Delay(WriteStallKind::MemTable) => 4,
            Self::Stop(WriteStallKind::PendingCompactionBytes) => 5,
            Self::Stop(WriteStallKind::L0Files) => 6,
            Self::Stop(WriteStallKind::WriteBufferManager) => 7,
            Self::Stop(WriteStallKind::MemTable) => 8,
        }
    }

    /// 合并多个 `ColumnFamily` 的压力决策, 保留最严格等级 (`Stop > Delay > None`).
    #[inline]
    pub fn max_severity(self, other: Self) -> Self {
        if other.severity_rank() > self.severity_rank() {
            other
        } else {
            self
        }
    }
}

struct TokenBucket {
    rate_bytes_per_sec: u64,
    tokens: f64,
    max_burst: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rate_bytes_per_sec: u64) -> Self {
        let rate = rate_bytes_per_sec.max(1);
        let max_burst = (rate as f64) * 0.25;
        Self {
            rate_bytes_per_sec: rate,
            tokens: max_burst,
            max_burst,
            last_refill: Instant::now(),
        }
    }

    fn take_wait_duration(&mut self, bytes: usize) -> Duration {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens =
            (self.tokens + elapsed * (self.rate_bytes_per_sec as f64)).min(self.max_burst);
        self.tokens -= bytes as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            let deficit = -self.tokens;
            let secs = (deficit / (self.rate_bytes_per_sec as f64)).min(0.1);
            Duration::from_secs_f64(secs)
        }
    }
}

/// 四维梯度写停顿与令牌桶背压控制器.
pub struct WriteStallController {
    stats: Option<Arc<Statistics>>,
    bucket: Mutex<TokenBucket>,
    stop_lock: Mutex<()>,
    stop_cv: Condvar,
}

impl WriteStallController {
    pub fn new(delayed_write_rate_bytes_per_sec: u64, stats: Option<Arc<Statistics>>) -> Self {
        Self {
            stats,
            bucket: Mutex::new(TokenBucket::new(delayed_write_rate_bytes_per_sec)),
            stop_lock: Mutex::new(()),
            stop_cv: Condvar::new(),
        }
    }

    /// 按 Stop 高于 Delay 的优先级评估 4 维写入压力.
    pub fn evaluate(p: &StallPressure) -> StallDecision {
        if p.imm_mem_full {
            return StallDecision::Stop(WriteStallKind::MemTable);
        }
        if p.write_buffer_full {
            return StallDecision::Stop(WriteStallKind::WriteBufferManager);
        }
        if p.l0_stop_trigger > 0 && p.l0_count >= p.l0_stop_trigger {
            return StallDecision::Stop(WriteStallKind::L0Files);
        }
        if p.hard_pending_limit > 0 && p.pending_compaction_bytes >= p.hard_pending_limit {
            return StallDecision::Stop(WriteStallKind::PendingCompactionBytes);
        }
        if p.l0_slowdown_trigger > 0 && p.l0_count >= p.l0_slowdown_trigger {
            return StallDecision::Delay(WriteStallKind::L0Files);
        }
        if p.soft_pending_limit > 0 && p.pending_compaction_bytes >= p.soft_pending_limit {
            return StallDecision::Delay(WriteStallKind::PendingCompactionBytes);
        }
        StallDecision::None
    }

    /// 申请写入准入; `no_slowdown = true` 遇背压立即返回 `Error::Busy`.
    #[cfg(test)]
    pub fn acquire_permission<F>(
        &self,
        bytes: usize,
        no_slowdown: bool,
        mut sample_pressure: F,
        check_bg_error: impl Fn() -> Option<Error>,
    ) -> Result<()>
    where
        F: FnMut() -> StallPressure,
    {
        self.acquire_permission_with_decision(
            bytes,
            no_slowdown,
            || Self::evaluate(&sample_pressure()),
            check_bg_error,
        )
    }

    /// 基于直接聚合的 `StallDecision` 申请写入准入 (适用于多 `ColumnFamily` 独立评估归约).
    pub fn acquire_permission_with_decision<F>(
        &self,
        bytes: usize,
        no_slowdown: bool,
        mut sample_decision: F,
        check_bg_error: impl Fn() -> Option<Error>,
    ) -> Result<()>
    where
        F: FnMut() -> StallDecision,
    {
        loop {
            if let Some(bg_err) = check_bg_error() {
                return Err(bg_err);
            }
            match sample_decision() {
                StallDecision::None => return Ok(()),
                StallDecision::Stop(kind) => {
                    if no_slowdown {
                        self.record_no_slowdown();
                        return Err(Error::Busy(format!(
                            "write stalled ({kind:?}) with no_slowdown=true"
                        )));
                    }
                    self.record_stall_count(kind);
                    let start = Instant::now();
                    {
                        let mut guard = self.stop_lock.lock();
                        if check_bg_error().is_none()
                            && matches!(sample_decision(), StallDecision::Stop(_))
                        {
                            self.stop_cv.wait(&mut guard);
                        }
                    }
                    self.record_stall_duration(kind, start.elapsed());
                }
                StallDecision::Delay(kind) => {
                    if no_slowdown {
                        self.record_no_slowdown();
                        return Err(Error::Busy(format!(
                            "write delayed ({kind:?}) with no_slowdown=true"
                        )));
                    }
                    self.record_stall_count(kind);
                    if let Some(stats) = &self.stats {
                        stats
                            .write_stall_delayed_bytes
                            .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    let wait_dur = self.bucket.lock().take_wait_duration(bytes);
                    if !wait_dur.is_zero() {
                        std::thread::sleep(wait_dur);
                        self.record_stall_duration(kind, wait_dur);
                    }
                    return Ok(());
                }
            }
        }
    }

    /// 后台 Flush / Compaction 推进或触发 `BackgroundError` 时唤醒全部阻塞写入者.
    pub fn notify_progress(&self) {
        let _guard = self.stop_lock.lock();
        self.stop_cv.notify_all();
    }

    fn record_no_slowdown(&self) {
        if let Some(stats) = &self.stats {
            stats
                .write_stall_no_slowdown_rejects
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn record_stall_count(&self, kind: WriteStallKind) {
        if let Some(stats) = &self.stats {
            stats.write_stall_counts[kind as usize]
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn record_stall_duration(&self, kind: WriteStallKind, dur: Duration) {
        if let Some(stats) = &self.stats {
            stats.write_stall_durations[kind as usize].record(dur.as_micros() as u64);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn stall_evaluates_four_dimensions_and_priority() {
        let ok = StallPressure {
            l0_count: 1,
            l0_slowdown_trigger: 8,
            l0_stop_trigger: 16,
            pending_compaction_bytes: 100,
            soft_pending_limit: 1000,
            hard_pending_limit: 2000,
            ..Default::default()
        };
        assert_eq!(WriteStallController::evaluate(&ok), StallDecision::None);

        let l0_delay = StallPressure { l0_count: 8, ..ok };
        assert_eq!(
            WriteStallController::evaluate(&l0_delay),
            StallDecision::Delay(WriteStallKind::L0Files)
        );

        let pending_delay = StallPressure {
            pending_compaction_bytes: 1000,
            ..ok
        };
        assert_eq!(
            WriteStallController::evaluate(&pending_delay),
            StallDecision::Delay(WriteStallKind::PendingCompactionBytes)
        );

        let imm_stop = StallPressure {
            imm_mem_full: true,
            ..l0_delay
        };
        assert_eq!(
            WriteStallController::evaluate(&imm_stop),
            StallDecision::Stop(WriteStallKind::MemTable)
        );

        let wbm_stop = StallPressure {
            write_buffer_full: true,
            ..ok
        };
        assert_eq!(
            WriteStallController::evaluate(&wbm_stop),
            StallDecision::Stop(WriteStallKind::WriteBufferManager)
        );
    }

    #[test]
    fn stall_no_slowdown_returns_busy_immediately() {
        let stats = Arc::new(Statistics::new());
        let ctrl = WriteStallController::new(1024 * 1024, Some(Arc::clone(&stats)));
        let pressure = StallPressure {
            l0_count: 8,
            l0_slowdown_trigger: 8,
            l0_stop_trigger: 16,
            ..Default::default()
        };
        let err = ctrl
            .acquire_permission(256, true, || pressure, || None)
            .expect_err("must reject no_slowdown");
        assert!(matches!(err, Error::Busy(_)));
        assert_eq!(stats.snapshot().write_stall_no_slowdown_rejects, 1);
    }

    #[test]
    fn stall_stop_wakes_immediately_on_signal_or_bg_error() {
        let ctrl = Arc::new(WriteStallController::new(1024 * 1024, None));
        let stopped = Arc::new(AtomicBool::new(true));
        let ctrl_c = Arc::clone(&ctrl);
        let stopped_c = Arc::clone(&stopped);

        let start = Instant::now();
        let h = thread::spawn(move || {
            ctrl_c.acquire_permission(
                64,
                false,
                || StallPressure {
                    imm_mem_full: stopped_c.load(Ordering::Acquire),
                    ..Default::default()
                },
                || None,
            )
        });
        thread::sleep(Duration::from_millis(20));
        stopped.store(false, Ordering::Release);
        ctrl.notify_progress();
        h.join().expect("join").expect("ok");
        assert!(start.elapsed() < Duration::from_secs(1));

        let ctrl2 = Arc::clone(&ctrl);
        let has_err = Arc::new(AtomicBool::new(false));
        let has_err_c = Arc::clone(&has_err);
        let h2 = thread::spawn(move || {
            ctrl2.acquire_permission(
                64,
                false,
                || StallPressure {
                    imm_mem_full: true,
                    ..Default::default()
                },
                || {
                    if has_err_c.load(Ordering::Acquire) {
                        Some(Error::BackgroundError("disk full".into()))
                    } else {
                        None
                    }
                },
            )
        });
        thread::sleep(Duration::from_millis(20));
        has_err.store(true, Ordering::Release);
        ctrl.notify_progress();
        let res = h2.join().expect("join2").expect_err("must fail bg");
        assert!(matches!(res, Error::BackgroundError(_)));
    }

    #[test]
    fn token_bucket_smoothly_paces_delayed_writes() {
        let stats = Arc::new(Statistics::new());
        let ctrl = WriteStallController::new(100_000, Some(Arc::clone(&stats)));
        let pressure = StallPressure {
            l0_count: 8,
            l0_slowdown_trigger: 8,
            l0_stop_trigger: 16,
            ..Default::default()
        };
        ctrl.acquire_permission(512, false, || pressure, || None)
            .expect("delay passes");
        let snap = stats.snapshot();
        assert_eq!(snap.write_stall_delayed_bytes, 512);
        assert!(snap.write_stall_counts[WriteStallKind::L0Files as usize] >= 1);
    }

    #[test]
    fn stall_decision_max_severity_preserves_strictest_priority() {
        let none = StallDecision::None;
        let delay_pending = StallDecision::Delay(WriteStallKind::PendingCompactionBytes);
        let delay_l0 = StallDecision::Delay(WriteStallKind::L0Files);
        let stop_pending = StallDecision::Stop(WriteStallKind::PendingCompactionBytes);
        let stop_l0 = StallDecision::Stop(WriteStallKind::L0Files);
        let stop_mem = StallDecision::Stop(WriteStallKind::MemTable);

        assert_eq!(none.max_severity(delay_pending), delay_pending);
        assert_eq!(delay_pending.max_severity(delay_l0), delay_l0);
        assert_eq!(delay_l0.max_severity(stop_pending), stop_pending);
        assert_eq!(stop_pending.max_severity(stop_l0), stop_l0);
        assert_eq!(stop_l0.max_severity(stop_mem), stop_mem);
        assert_eq!(stop_l0.max_severity(none), stop_l0);
    }
}
