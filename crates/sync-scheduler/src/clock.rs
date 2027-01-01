//! 可注入时钟（issue #61 验收：可注入时钟的定时器测试，避免真实等待）。
//!
//! 调度核只通过 [`Clock::now_ms`] 读时间；生产用 [`SystemClock`]（Unix
//! epoch 毫秒），测试用 [`ManualClock`] 手动推进/回拨时间来模拟间隔、退避
//! 与休眠唤醒后的时钟跳跃。

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 时间戳（Unix epoch 毫秒；可为负以表示 1970 之前）。
pub type TimestampMs = i64;

/// 时钟抽象：返回当前 Unix epoch 毫秒。
pub trait Clock: Send + Sync {
    /// 当前时间（Unix epoch 毫秒）。
    fn now_ms(&self) -> TimestampMs;
}

/// 系统时钟（生产默认）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> TimestampMs {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
            Err(err) => -i64::try_from(err.duration().as_millis()).unwrap_or(i64::MAX),
        }
    }
}

/// 手动时钟（测试与确定性驱动）。
///
/// 所有方法接受 `&self`，可在多线程间共享；推进不触发任何调度，由调用方
/// 显式 `tick` / `wake`（或注入的驱动器推进）。
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicI64,
}

impl ManualClock {
    /// 以 `now_ms` 为起点创建。
    pub fn new(now_ms: TimestampMs) -> Self {
        Self {
            now_ms: AtomicI64::new(now_ms),
        }
    }

    /// 直接设置当前时间。
    pub fn set_ms(&self, now_ms: TimestampMs) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    /// 推进（允许负值回拨）并返回新时间。
    pub fn advance_ms(&self, delta_ms: TimestampMs) -> TimestampMs {
        let mut current = self.now_ms.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(delta_ms);
            match self
                .now_ms
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> TimestampMs {
        self.now_ms.load(Ordering::SeqCst)
    }
}
