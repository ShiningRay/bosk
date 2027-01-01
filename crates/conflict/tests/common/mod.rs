#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

pub struct TestRepo {
    root: PathBuf,
}

impl TestRepo {
    pub fn init() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "bosk-conflict-test-{}-{nanos}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let repo = Self { root };
        repo.git_ok(&["init", "-b", "main"]);
        repo.git_ok(&["config", "user.name", "Bosk Conflict Test"]);
        repo.git_ok(&["config", "user.email", "bosk-conflict@example.test"]);
        repo.git_ok(&["config", "commit.gpgsign", "false"]);
        repo.git_ok(&["config", "core.autocrlf", "false"]);
        repo.git_ok(&["config", "core.safecrlf", "false"]);
        repo.git_ok(&["config", "core.eol", "lf"]);
        repo.git_ok(&["config", "merge.conflictStyle", "merge"]);
        repo
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn run_git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    pub fn git_ok(&self, args: &[&str]) -> String {
        let output = self.run_git(args);
        assert!(
            output.status.success(),
            "git {:?} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn git_fail(&self, args: &[&str]) -> Output {
        let output = self.run_git(args);
        assert!(
            !output.status.success(),
            "git {:?} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub fn write_file(&self, rel: &str, content: &str) {
        let target = self.root.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, content).unwrap();
    }

    pub fn read_file(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }

    pub fn remove_file(&self, rel: &str) {
        fs::remove_file(self.root.join(rel)).unwrap();
    }

    pub fn commit_all(&self, message: &str) -> String {
        self.git_ok(&["add", "-A"]);
        self.git_ok(&["commit", "-m", message]);
        self.head()
    }

    pub fn head(&self) -> String {
        self.git_ok(&["rev-parse", "HEAD"]).trim().to_string()
    }

    pub fn branch(&self) -> String {
        self.git_ok(&["branch", "--show-current"])
            .trim()
            .to_string()
    }

    pub fn status_porcelain(&self) -> String {
        self.git_ok(&["status", "--porcelain"])
            .replace("\r\n", "\n")
    }

    pub fn status_for(&self, path: &str) -> String {
        self.git_ok(&["status", "--porcelain", "--", path])
            .replace("\r\n", "\n")
    }

    pub fn unmerged(&self) -> String {
        self.git_ok(&["ls-files", "-u"])
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
