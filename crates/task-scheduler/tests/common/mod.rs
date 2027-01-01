//! 测试共用小工具：栅栏 Gate + 确定性轮询 wait_until。

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 栅栏：任务闭包阻塞在 `wait_open`，主测试线程 `open` 放行（确定性时序控制）。
#[derive(Clone, Default)]
pub struct Gate {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    /// 新栅栏（关闭状态）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 阻塞直到放行。
    pub fn wait_open(&self) {
        let (mutex, condvar) = &*self.inner;
        let mut open = mutex.lock().unwrap();
        while !*open {
            open = condvar.wait(open).unwrap();
        }
    }

    /// 放行所有等待者。
    pub fn open(&self) {
        let (mutex, condvar) = &*self.inner;
        let mut open = mutex.lock().unwrap();
        *open = true;
        condvar.notify_all();
    }
}

/// 在 deadline 内轮询等待条件成立（只用于「等待已确定会发生的事」，不用作弱断言）。
pub fn wait_until(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if check() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}
