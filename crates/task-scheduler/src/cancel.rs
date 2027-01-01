//! 可取消令牌（issue #14）：可克隆、cheap 的协作式取消信号。
//!
//! 任务闭包收到 [`CancelToken`] 的克隆，在安全点轮询 [`CancelToken::is_cancelled`]
//! 或用 [`CancelToken::check`] 早退；句柄/槽位侧调用 [`CancelToken::cancel`] 触发。
//! 实现为 `Arc<AtomicBool>`：克隆只是 Arc 引用计数 +1，读取是无锁原子 load。

use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 协作式取消信号：可克隆（cheap）、无锁读取、幂等触发。
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    cancelled: AtomicBool,
}

impl CancelToken {
    /// 新令牌（未取消）。
    pub fn new() -> Self {
        Self {
            inner: Arc::default(),
        }
    }

    /// 是否已取消（无锁原子读；任务闭包的热路径安全点）。
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// 取消时返回 [`Err(Cancelled)`]，配合 `?` 早退。
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// 触发取消（幂等；Release 保证其他线程观察到）。
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
    }
}

/// 取消错误（[`CancelToken::check`] 的 `Err` 侧）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("operation cancelled")
    }
}

impl Error for Cancelled {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_shares_state_and_check_reports() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        assert_eq!(token.check(), Ok(()));
        clone.cancel();
        assert!(token.is_cancelled());
        assert_eq!(token.check(), Err(Cancelled));
        token.cancel(); // 幂等
        assert!(clone.is_cancelled());
    }

    #[test]
    fn cancelled_error_displays() {
        assert_eq!(Cancelled.to_string(), "operation cancelled");
    }
}
