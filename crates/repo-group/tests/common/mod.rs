//! 真实临时 git 仓库测试夹具（不 mock）：本地 bare 远端 + submodule +
//! linked worktree，全部由真实 `git` CLI 创建。

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_ENV: AtomicU64 = AtomicU64::new(0);

pub struct TestEnv {
    root: PathBuf,
}

impl TestEnv {
    pub fn new() -> Self {
        let id = NEXT_TEST_ENV.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "bosk-repo-group-test-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create test root");
        let root = fs::canonicalize(&root).unwrap_or(root);
        let root = {
            let text = root.to_string_lossy().into_owned();
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                PathBuf::from(rest)
            } else {
                root
            }
        };
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .stdin(Stdio::null())
            .output()
            .expect("spawn git")
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.git_output(dir, args);
        assert!(
            output.status.success(),
            "git -C {} {args:?} failed (exit {:?})\nstdout: {}\nstderr: {}",
            dir.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub fn init_repo(&self, name: &str) -> PathBuf {
        let repo = self.path(name);
        fs::create_dir_all(&repo).expect("create repo dir");
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        self.git(&repo, &["config", "user.name", "Bosk Tester"]);
        self.git(&repo, &["config", "user.email", "tester@example.com"]);
        self.git(&repo, &["config", "core.autocrlf", "false"]);
        self.git(&repo, &["config", "commit.gpgsign", "false"]);
        let hooks = repo.join(".git").join("hooks-empty");
        fs::create_dir_all(&hooks).expect("create empty hooks dir");
        let hooks_arg = native_text(&hooks);
        self.git(&repo, &["config", "core.hooksPath", &hooks_arg]);
        repo
    }

    pub fn init_bare(&self, name: &str) -> PathBuf {
        let bare = self.path(name);
        fs::create_dir_all(&bare).expect("create bare dir");
        let output = Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&bare)
            .stdin(Stdio::null())
            .output()
            .expect("spawn git init --bare");
        assert!(
            output.status.success(),
            "git init --bare failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        self.git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        bare
    }

    pub fn write_file(&self, repo: &Path, rel: &str, contents: &str) {
        let path = repo.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, contents).expect("write fixture file");
    }

    pub fn read_file(&self, repo: &Path, rel: &str) -> String {
        fs::read_to_string(repo.join(rel)).expect("read fixture file")
    }

    pub fn commit_file(&self, repo: &Path, rel: &str, contents: &str, message: &str) -> String {
        self.write_file(repo, rel, contents);
        self.git(repo, &["add", "--", rel]);
        self.git(repo, &["commit", "-q", "-m", message]);
        self.head(repo)
    }

    pub fn head(&self, repo: &Path) -> String {
        self.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    pub fn push_branch(&self, repo: &Path, bare: &Path, branch: &str) {
        let url = file_url(bare);
        self.git(
            repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "push",
                "-q",
                &url,
                branch,
            ],
        );
    }

    pub fn clone_repo(&self, source: &Path, dest_name: &str) -> PathBuf {
        let dest = self.path(dest_name);
        let source_text = native_text(source);
        let output = Command::new("git")
            .args(["clone", "-q", "-b", "main"])
            .arg(&source_text)
            .arg(&dest)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .output()
            .expect("spawn git clone");
        assert!(
            output.status.success(),
            "git clone {source_text} failed (exit {:?})\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        self.git(&dest, &["config", "user.name", "Bosk Tester"]);
        self.git(&dest, &["config", "user.email", "tester@example.com"]);
        self.git(&dest, &["config", "core.autocrlf", "false"]);
        self.git(&dest, &["config", "commit.gpgsign", "false"]);
        dest
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 平台原生路径字符串（与 `repo-group` 的 argv 构造一致）。
pub fn native_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 本地 `file://` URL（Windows `C:\...` → `file:///C:/...`，Unix → `file:///...`）。
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        format!("file:///{text}")
    } else {
        format!("file://{text}")
    }
}

pub fn normalized(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    });
    let text = canonical.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    PathBuf::from(text)
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    fn key(path: &Path) -> String {
        let mut key = normalized(path).to_string_lossy().replace('\\', "/");
        while key.len() > 1 && key.ends_with('/') {
            key.pop();
        }
        #[cfg(windows)]
        {
            key.make_ascii_lowercase();
        }
        key
    }
    key(a) == key(b)
}

/// 含 submodule（本地 bare 远端）+ linked worktree 的仓库组 fixture。
pub struct SubmoduleGroupFixture {
    pub main: PathBuf,
    pub linked_worktree: PathBuf,
    pub sub_work: PathBuf,
    pub sub_bare: PathBuf,
    pub initial_commit: String,
    pub sub_v1: String,
    pub sub_v2: String,
    pub add_sub_commit: String,
}

pub fn build_submodule_group(env: &TestEnv) -> SubmoduleGroupFixture {
    let sub_work = env.init_repo("sub-work");
    let sub_v1 = env.commit_file(&sub_work, "a.txt", "sub v1\n", "sub v1");
    let sub_v2 = env.commit_file(&sub_work, "a.txt", "sub v2\n", "sub v2");
    let sub_bare = env.init_bare("sub-origin.git");
    env.push_branch(&sub_work, &sub_bare, "main");

    let main = env.init_repo("main");
    let initial_commit = env.commit_file(&main, "root.txt", "root\n", "initial");
    let sub_url = file_url(&sub_bare);
    env.git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "sub",
        ],
    );
    env.git(&main, &["commit", "-q", "-m", "add sub"]);
    let add_sub_commit = env.head(&main);

    let linked_worktree = env.path("wt-feature");
    let wt_text = native_text(&linked_worktree);
    env.git(
        &main,
        &["worktree", "add", "-b", "feature/x", "--", &wt_text],
    );

    SubmoduleGroupFixture {
        main,
        linked_worktree,
        sub_work,
        sub_bare,
        initial_commit,
        sub_v1,
        sub_v2,
        add_sub_commit,
    }
}

/// 仅含 linked worktree 的主仓 fixture（两个提交）。
pub struct MainWorktreeFixture {
    pub main: PathBuf,
    pub linked_worktree: PathBuf,
    pub first_commit: String,
    pub head: String,
}

pub fn build_main_with_worktree(env: &TestEnv) -> MainWorktreeFixture {
    let main = env.init_repo("main");
    let first_commit = env.commit_file(&main, "root.txt", "root\n", "first");
    let head = env.commit_file(&main, "second.txt", "second\n", "second");
    let linked_worktree = env.path("wt-feature");
    let wt_text = native_text(&linked_worktree);
    env.git(
        &main,
        &["worktree", "add", "-b", "feature/x", "--", &wt_text],
    );
    MainWorktreeFixture {
        main,
        linked_worktree,
        first_commit,
        head,
    }
}

/// 嵌套 submodule fixture：main → sub → nested（各自本地 bare 远端）。
pub struct NestedSubmoduleFixture {
    pub main: PathBuf,
    pub sub_work: PathBuf,
    pub sub_bare: PathBuf,
    pub nested_work: PathBuf,
    pub nested_bare: PathBuf,
    pub nested_sha: String,
}

pub fn build_nested_submodule_fixture(env: &TestEnv) -> NestedSubmoduleFixture {
    let nested_work = env.init_repo("nested-work");
    let nested_sha = env.commit_file(&nested_work, "n.txt", "nested v1\n", "nested v1");
    let nested_bare = env.init_bare("nested-origin.git");
    env.push_branch(&nested_work, &nested_bare, "main");

    let sub_work = env.init_repo("sub-work");
    env.commit_file(&sub_work, "a.txt", "sub v1\n", "sub v1");
    let nested_url = file_url(&nested_bare);
    env.git(
        &sub_work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &nested_url,
            "nested",
        ],
    );
    env.git(&sub_work, &["commit", "-q", "-m", "add nested"]);
    let sub_bare = env.init_bare("sub-origin.git");
    env.push_branch(&sub_work, &sub_bare, "main");

    let main = env.init_repo("main");
    env.commit_file(&main, "root.txt", "root\n", "initial");
    let sub_url = file_url(&sub_bare);
    env.git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "sub",
        ],
    );
    env.git(&main, &["commit", "-q", "-m", "add sub"]);

    NestedSubmoduleFixture {
        main,
        sub_work,
        sub_bare,
        nested_work,
        nested_bare,
        nested_sha,
    }
}
