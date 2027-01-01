#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

/// 独立临时目录；Drop 尽力清理（Windows 偶有句柄延迟，忽略错误）。
pub struct TempRoot {
    pub path: PathBuf,
}

impl TempRoot {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let seq = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "bosk-sync-scheduler-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 跑一条 git 夹具命令（失败即 panic 带 stdout/stderr）。
pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}\n{}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn write_file(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    std::fs::write(&path, content).expect("write file");
}

pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

pub fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

pub fn init_repo_with_commit(path: &Path) -> String {
    std::fs::create_dir_all(path).expect("create repo dir");
    git(path, &["init", "-q"]);
    git(path, &["config", "user.email", "test@example.com"]);
    git(path, &["config", "user.name", "Test"]);
    write_file(path, "README.md", "hello\n");
    commit_all(path, "initial")
}

/// 「bare 远端 + seed 上游工作仓 + local 本地克隆」夹具。
pub struct Fixture {
    pub root: TempRoot,
    pub bare: PathBuf,
    pub seed: PathBuf,
    pub local: PathBuf,
}

impl Fixture {
    pub fn new(tag: &str) -> Self {
        let root = TempRoot::new(tag);
        let bare = root.join("origin.git");
        let seed = root.join("seed");
        let local = root.join("local");
        std::fs::create_dir_all(&bare).expect("create bare dir");
        git(&bare, &["init", "--bare", "-q", "-b", "main"]);
        std::fs::create_dir_all(&seed).expect("create seed dir");
        git(&seed, &["init", "-q"]);
        git(&seed, &["config", "user.email", "seed@test"]);
        git(&seed, &["config", "user.name", "Seed"]);
        write_file(&seed, "shared.txt", "base\n");
        commit_all(&seed, "base");
        git(
            &seed,
            &["remote", "add", "origin", bare.to_str().expect("utf8 bare")],
        );
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        git(
            &root.path,
            &[
                "clone",
                "-q",
                "--no-hardlinks",
                bare.to_str().expect("utf8 bare"),
                local.to_str().expect("utf8 local"),
            ],
        );
        git(&local, &["config", "user.email", "local@test"]);
        git(&local, &["config", "user.name", "Local"]);
        git(&local, &["remote", "set-url", "origin", &file_url(&bare)]);
        Self {
            root,
            bare,
            seed,
            local,
        }
    }

    /// 模拟别人在 seed 上提交并推到 bare；返回新提交 oid。
    pub fn upstream_commit(&self, file: &str, content: &str, message: &str) -> String {
        write_file(&self.seed, file, content);
        let oid = commit_all(&self.seed, message);
        git(&self.seed, &["push", "-q", "origin", "main"]);
        oid
    }

    pub fn local_commit(&self, file: &str, content: &str, message: &str) -> String {
        write_file(&self.local, file, content);
        commit_all(&self.local, message)
    }
}

pub fn rev_parse(dir: &Path, rev: &str) -> String {
    git(dir, &["rev-parse", rev]).trim().to_string()
}

/// 工作区快照（不含 `.git`）：路径 → 字节内容。
pub fn worktree_snapshot(repo: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let entries = std::fs::read_dir(dir).expect("read dir");
        for entry in entries {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().expect("file type").is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(rel, std::fs::read(&path).expect("read worktree file"));
            }
        }
    }
    let mut snapshot = BTreeMap::new();
    walk(repo, repo, &mut snapshot);
    snapshot
}

/// 本地分支引用快照（`refs/heads/*`）。
pub fn local_branch_refs(repo: &Path) -> BTreeMap<String, String> {
    let output = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    );
    output
        .lines()
        .filter_map(|line| {
            let (name, oid) = line.split_once(' ')?;
            Some((name.to_string(), oid.trim().to_string()))
        })
        .collect()
}

pub fn wait_until<F>(timeout: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
