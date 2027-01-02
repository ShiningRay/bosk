//! 真实临时 git 仓库测试夹具（不 mock 数据）。

#![allow(dead_code)]

use std::fs;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_REPO: AtomicU64 = AtomicU64::new(0);

pub struct TestRepo {
    root: PathBuf,
    path: PathBuf,
}

// 每个集成测试二进制只使用其中一部分辅助方法。
#[allow(dead_code)]
impl TestRepo {
    pub fn new() -> Self {
        let id = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bosk-blame-test-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let path = root.join("repo");
        fs::create_dir_all(&path).expect("create repo dir");
        let repo = Self { root, path };
        repo.git(&["init", "-q"]);
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        repo.git(&["config", "user.name", "Bosk Tester"]);
        repo.git(&["config", "user.email", "tester@bosk.local"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        // 隔离用户全局 hooks，避免本机配置影响测试提交。
        repo.git(&["config", "core.hooksPath", ".git/hooks"]);
        repo
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git_output(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(args)
            .output()
            .expect("spawn git")
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = self.git_output(args);
        assert!(
            output.status.success(),
            "git {args:?} failed (exit {:?})\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// 写入/删除文本文件并提交（环境变量指定作者与时间，保证历史顺序确定）。
    pub fn commit(
        &self,
        author: (&str, &str),
        timestamp: i64,
        message: &str,
        changes: &[(&str, Option<&str>)],
    ) -> String {
        let byte_changes: Vec<(&str, Option<&[u8]>)> = changes
            .iter()
            .map(|(path, content)| (*path, content.map(str::as_bytes)))
            .collect();
        self.commit_bytes(author, timestamp, message, &byte_changes)
    }

    /// 写入/删除任意字节文件并提交（用于二进制、CRLF、无尾换行夹具）。
    pub fn commit_bytes(
        &self,
        author: (&str, &str),
        timestamp: i64,
        message: &str,
        changes: &[(&str, Option<&[u8]>)],
    ) -> String {
        for (rel, content) in changes {
            let path = self.path.join(rel);
            match content {
                Some(bytes) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).expect("create parent dirs");
                    }
                    fs::write(&path, bytes).expect("write fixture file");
                }
                None => {
                    if path.is_dir() {
                        fs::remove_dir_all(&path).expect("remove fixture dir");
                    } else if path.exists() {
                        fs::remove_file(&path).expect("remove fixture file");
                    }
                }
            }
        }
        let date = format!("{timestamp} +0000");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.path)
                .args(args)
                .env("GIT_AUTHOR_NAME", author.0)
                .env("GIT_AUTHOR_EMAIL", author.1)
                .env("GIT_COMMITTER_NAME", author.0)
                .env("GIT_COMMITTER_EMAIL", author.1)
                .env("GIT_AUTHOR_DATE", &date)
                .env("GIT_COMMITTER_DATE", &date)
                .output()
                .expect("spawn git with author env");
            assert!(
                output.status.success(),
                "git {args:?} failed (exit {:?})\nstdout: {}\nstderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", message]);
        self.head()
    }

    /// 用一次 `git fast-import` 生成一个含 `line_count` 行文件、`commit_count`
    /// 次逐行修改的真实仓库，并检出到工作区（取消测试需要足够长的真实 blame）。
    pub fn seed_blame_history(&self, file: &str, line_count: usize, commit_count: usize) {
        assert!(line_count > 0);
        let mut lines: Vec<String> = (0..line_count)
            .map(|index| format!("l{index:05} {}", "x".repeat(8)))
            .collect();
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git fast-import");
        {
            let stdin = child.stdin.take().expect("fast-import stdin");
            let mut writer = BufWriter::new(stdin);
            for revision in 0..=commit_count {
                if revision > 0 {
                    let index = (revision * 37) % line_count;
                    lines[index] = format!("l{index:05} r{revision:03} {}", "x".repeat(8));
                }
                let timestamp = 1_700_000_000i64 + revision as i64;
                let message = format!("commit {revision}");
                let content = format!("{}\n", lines.join("\n"));
                writeln!(writer, "commit refs/heads/main").expect("write fast-import commit");
                writeln!(
                    writer,
                    "author Blame Bot <blame@bosk.local> {timestamp} +0000"
                )
                .expect("write fast-import author");
                writeln!(
                    writer,
                    "committer Blame Bot <blame@bosk.local> {timestamp} +0000"
                )
                .expect("write fast-import committer");
                writeln!(writer, "data {}", message.len()).expect("write fast-import message len");
                writeln!(writer, "{message}").expect("write fast-import message");
                writeln!(writer, "M 100644 inline {file}").expect("write fast-import file");
                writeln!(writer, "data {}", content.len()).expect("write fast-import content len");
                write!(writer, "{content}").expect("write fast-import content");
            }
            writeln!(writer, "done").expect("write fast-import done");
            writer.flush().expect("flush fast-import stream");
        }
        let output = child.wait_with_output().expect("wait git fast-import");
        assert!(
            output.status.success(),
            "git fast-import failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        self.git(&["checkout", "-f", "main"]);
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 普通临时目录（用于非仓库/缺失路径场景）。
pub struct TempDir {
    path: PathBuf,
}

#[allow(dead_code)]
impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "bosk-blame-{label}-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(windows)]
pub fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let script = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='git.exe'\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ $_.ProcessId }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(unix)]
pub fn git_pids_with_marker(marker: &str) -> Vec<u32> {
    let output = Command::new("pgrep").args(["-f", marker]).output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub fn wait_for_git_process(marker: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while git_pids_with_marker(marker).is_empty() {
        assert!(
            Instant::now() < deadline,
            "git process with marker {marker} never appeared"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn assert_no_git_process(marker: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = git_pids_with_marker(marker);
        if remaining.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "git process(es) still alive after cancel: {remaining:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
