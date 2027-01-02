//! 真实临时 git 仓库测试夹具（不 mock 数据）。

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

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
            "bosk-history-search-test-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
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

    /// 写入/删除文件并提交（环境变量指定作者与时间，保证历史顺序确定）。
    ///
    /// `changes` 中 `Some(text)` 写入文件，`None` 删除文件；空字符串内容也合法。
    pub fn commit(
        &self,
        author: (&str, &str),
        timestamp: i64,
        message: &str,
        changes: &[(&str, Option<&str>)],
    ) -> String {
        for (rel, content) in changes {
            let path = self.path.join(rel);
            match content {
                Some(text) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).expect("create parent dirs");
                    }
                    fs::write(&path, text).expect("write fixture file");
                }
                None => {
                    if path.exists() {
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

    pub fn checkout_new_branch(&self, branch: &str) {
        self.git(&["checkout", "-q", "-b", branch]);
    }

    pub fn checkout(&self, branch: &str) {
        self.git(&["checkout", "-q", branch]);
    }

    /// 用一次 `git fast-import` 灌入 `count` 个线性提交（取消测试需要足够长
    /// 的真实历史；内容与消息均为真实 git 对象）。
    pub fn seed_fast_history(&self, count: usize) {
        let mut stream = String::new();
        for i in 1..=count {
            let ts = 1_700_000_000i64 + i as i64 * 60;
            let message = format!("c{i}");
            let content = format!("{i}\n");
            stream.push_str("commit refs/heads/main\n");
            stream.push_str(&format!("mark :{i}\n"));
            stream.push_str(&format!(
                "author Bosk Fast <fast@bosk.local> {ts} +0000\n\
                 committer Bosk Fast <fast@bosk.local> {ts} +0000\n"
            ));
            stream.push_str(&format!("data {}\n{}\n", message.len(), message));
            stream.push_str("M 100644 inline f.txt\n");
            stream.push_str(&format!("data {}\n{}", content.len(), content));
        }
        stream.push_str("done\n");
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git fast-import");
        child
            .stdin
            .take()
            .expect("fast-import stdin")
            .write_all(stream.as_bytes())
            .expect("write fast-import stream");
        let output = child.wait_with_output().expect("wait git fast-import");
        assert!(
            output.status.success(),
            "git fast-import failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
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

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "bosk-history-search-{label}-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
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
