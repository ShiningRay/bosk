//! 集成测试公共工具：临时 git 仓库、文件写入、批次/静默断言。
// 各测试二进制只用到其中一部分工具，整段放行 dead_code。
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use watcher::{ChangeBatch, RepoWatcher, WatchConfig};

static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 进程内唯一的临时目录（测试结束自动清理，尽力而为）。
pub struct TempRepo(PathBuf);

impl TempRepo {
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// 在仓库内写一个文件（父目录须已存在：目录创建事件会混入批次路径集，
    /// 先建目录可让断言只看文件路径，保持确定性）。
    pub fn write(&self, rel: &str, content: &str) {
        let path = self.0.join(rel);
        std::fs::write(path, content).expect("write test file");
    }

    /// 在仓库内建目录（watcher 启动之前用）。
    pub fn mkdir(&self, rel: &str) {
        std::fs::create_dir_all(self.0.join(rel)).expect("mkdir test dir");
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unique_dir(prefix: &str, tag: &str) -> PathBuf {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "bosk-watcher-{prefix}-{}-{seq}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// `git init` 一个临时仓库（issue #13：测试用真实 git 仓库）。
pub fn init_git_repo(tag: &str) -> TempRepo {
    let dir = unique_dir("test", tag);
    let output = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .output()
        .expect("spawn git; tests require git on PATH");
    assert!(
        output.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    TempRepo(dir)
}

/// 无 `.git` 的普通临时目录（纯工作区监听路径）。
pub fn init_plain_dir(tag: &str) -> TempRepo {
    TempRepo(unique_dir("plain", tag))
}

/// 启动 watcher（失败直接 panic，测试语义）。
pub fn start(repo: &Path, config: WatchConfig) -> (RepoWatcher, Receiver<ChangeBatch>) {
    // macOS FSEvents 的 watch 起点按事件 ID 捕获，但刚写完的 fixture 事件
    // （git init / mkdir / 预置文件）可能尚未分配事件 ID，启动流后会被回放。
    // 先静置让事件落定，再把启动后短时间内可能回放的旧批次排空，保证用例
    // 从干净通道开始。其它平台（inotify / ReadDirectoryChangesW）不会回放。
    #[cfg(target_os = "macos")]
    std::thread::sleep(Duration::from_millis(300));
    let debounce = config.debounce;
    let (watcher, rx) = RepoWatcher::with_config(repo, config).expect("start watcher");
    #[cfg(target_os = "macos")]
    {
        let deadline = Instant::now() + debounce + Duration::from_millis(500);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(_stale_batch) => continue,
                Err(_) => break,
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = debounce;
    (watcher, rx)
}

/// 等一个批次（超时视为失败）。
pub fn expect_batch(rx: &Receiver<ChangeBatch>, wait: Duration) -> ChangeBatch {
    let started = Instant::now();
    match rx.recv_timeout(wait) {
        Ok(batch) => {
            eprintln!(
                "[test] batch arrived after {}ms, raw_events={}",
                started.elapsed().as_millis(),
                batch.raw_event_count()
            );
            batch
        }
        Err(RecvTimeoutError::Timeout) => panic!("expected a ChangeBatch within {wait:?}"),
        Err(RecvTimeoutError::Disconnected) => panic!("watcher stopped before batch arrived"),
    }
}

/// 断言静默：窗口 + 余量内不得有批次到达。
pub fn expect_silence(rx: &Receiver<ChangeBatch>, wait: Duration) {
    match rx.recv_timeout(wait) {
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => panic!("watcher stopped unexpectedly"),
        Ok(batch) => panic!(
            "expected silence, got batch: refs={} index={} worktree_paths={:?}",
            batch.refs_changed(),
            batch.index_changed(),
            batch.worktree_paths().iter().collect::<Vec<_>>()
        ),
    }
}
