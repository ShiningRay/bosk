//! 真实临时 git 仓库测试夹具（不 mock）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use git_engine::Oid;

static NEXT_REPO: AtomicU64 = AtomicU64::new(0);

pub struct TestRepo {
    root: PathBuf,
    path: PathBuf,
    hooks: PathBuf,
    tmp: PathBuf,
}

// 每个集成测试二进制都会单独编译本夹具，各自只使用其中一部分辅助方法。
#[allow(dead_code)]
impl TestRepo {
    pub fn new() -> Self {
        let id = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "bosk-git-write-test-{}-{id}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = root.join("repo");
        let hooks = path.join(".git").join("hooks");
        let tmp = root.join("tmp");
        fs::create_dir_all(&path).expect("create repo dir");
        fs::create_dir_all(&tmp).expect("create tmp dir");
        let repo = Self {
            root,
            path,
            hooks,
            tmp,
        };
        repo.git(&["init", "-q"]);
        repo.git(&["config", "user.name", "Bosk Tester"]);
        repo.git(&["config", "user.email", "tester@example.com"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        // 隔离用户全局 core.hooksPath，确保测试只运行本夹具安装的 hooks。
        let hooks_arg = repo.hooks.to_string_lossy().replace('\\', "/");
        repo.git(&["config", "core.hooksPath", &hooks_arg]);
        repo
    }

    /// 新建仓库并把未出生 HEAD 指向 `refs/heads/main`，避免依赖全局
    /// `init.defaultBranch` 配置。
    pub fn new_on_main() -> Self {
        let repo = Self::new();
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        repo
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn tmp_dir(&self) -> &Path {
        &self.tmp
    }

    pub fn tmp_is_empty(&self) -> bool {
        fs::read_dir(&self.tmp)
            .expect("read tmp dir")
            .next()
            .is_none()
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

    pub fn write_file(&self, rel: &str, contents: &str) {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, contents).expect("write fixture file");
    }

    pub fn add_file(&self, rel: &str, contents: &str) {
        self.write_file(rel, contents);
        self.git(&["add", "--", rel]);
    }

    pub fn write_hook(&self, name: &str, script: &str) {
        fs::create_dir_all(&self.hooks).expect("create hooks dir");
        let path = self.hooks.join(name);
        fs::write(&path, script).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&path).expect("hook metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).expect("chmod hook");
        }
    }

    pub fn read_git_file(&self, rel: &str) -> String {
        fs::read_to_string(self.path.join(".git").join(rel)).expect("read git dir file")
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    pub fn head_oid(&self) -> Oid {
        Oid::from_hex(self.head().trim()).expect("valid 40-hex HEAD oid")
    }

    pub fn rev_oid(&self, rev: &str) -> Oid {
        let hex = self.git(&["rev-parse", "--verify", rev]);
        Oid::from_hex(hex.trim()).expect("valid 40-hex oid")
    }

    /// 写入文件、`git add` 并提交，返回新 HEAD oid。
    pub fn commit_file(&self, rel: &str, contents: &str, message: &str) -> Oid {
        self.add_file(rel, contents);
        self.git(&["commit", "-q", "-m", message]);
        self.head_oid()
    }

    /// `git add -A` 后提交全部改动，返回新 HEAD oid。
    pub fn commit_all(&self, message: &str) -> Oid {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.head_oid()
    }

    /// 指定 revision 的父提交数量。
    pub fn parent_count(&self, rev: &str) -> usize {
        let line = self.git(&["rev-list", "--parents", "-n", "1", rev]);
        line.split_whitespace().count().saturating_sub(1)
    }

    /// 从旧到新的提交标题列表（`git log --reverse --format=%s <rev>`）。
    pub fn log_subjects(&self, rev: &str) -> Vec<String> {
        self.git(&["log", "--reverse", "--format=%s", rev])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// 指定 revision 下的文件内容；路径不存在时返回 `None`。
    pub fn file_at(&self, rev: &str, path: &str) -> Option<String> {
        let output = self.git_output(&["show", &format!("{rev}:{path}")]);
        if output.status.success() {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            None
        }
    }

    /// 指定 revision 树中的全部文件路径（`git ls-tree -r --name-only`）。
    pub fn tree_files(&self, rev: &str) -> Vec<String> {
        self.git(&["ls-tree", "-r", "--name-only", rev])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn head_message(&self) -> String {
        let raw = self.git(&["cat-file", "commit", "HEAD"]);
        let message = raw
            .find("\n\n")
            .map(|index| &raw[index + 2..])
            .unwrap_or(raw.as_str());
        message.to_owned()
    }

    pub fn rev_count(&self) -> String {
        self.git(&["rev-list", "--count", "HEAD"]).trim().to_owned()
    }

    pub fn status_porcelain(&self) -> String {
        self.git(&["status", "--porcelain"])
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
