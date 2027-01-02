#![allow(dead_code)]

//! 仓库列表面板集成测试共享夹具（真实 git 仓库组 + 临时目录清理）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ui_workbench::{
    RepoStatusPhase, RootScanPhase, WorkspaceHub, WorkspaceHubConfig, WorkspaceSnapshot,
    normalize_absolute_path, path_key,
};

/// 临时目录（Drop 时强制删除，含 Windows 只读 git object 文件处理）。
pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "bosk-repo-list-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = remove_tree(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        let path = canonicalize_clean(&path);
        Self { path }
    }

    pub fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = remove_tree(&self.path);
    }
}

pub fn canonicalize_clean(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return normalize_absolute_path(Path::new(&format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return normalize_absolute_path(Path::new(rest));
        }
    }
    normalize_absolute_path(&canonical)
}

/// 递归删除（Windows 上 git 对象可能只读，先清只读位）。
pub fn remove_tree(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    clear_readonly_recursive(path);
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if path.is_file() => {
            let _ = err;
            fs::remove_file(path)
        }
        Err(err) => Err(err),
    }
}

// Windows 清理 git 只读对象文件；Unix 分支用 PermissionsExt 补写位。
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_recursive(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    clear_readonly_recursive(&entry.path());
                }
            }
        } else if meta.permissions().readonly() {
            #[cfg(windows)]
            {
                let mut permissions = meta.permissions();
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut permissions = meta.permissions();
                permissions.set_mode(permissions.mode() | 0o200);
                let _ = fs::set_permissions(path, permissions);
            }
        }
    }
}

pub fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_DATE", "2026-01-02T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn git_output(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo dir");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "test@bosk.local"]);
    git(dir, &["config", "user.name", "Bosk Test"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("README.md"), "# fixture\n").expect("write README");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

pub fn commit_file(dir: &Path, rel: &str, content: &str, message: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, content).expect("write fixture file");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// 完整 fixture 仓库组：嵌套（group/deep/gamma）、worktree、submodule、
/// bare、剪枝目录（node_modules）、嵌套仓库停止下探，以及真实远程
/// ahead/behind 与 dirty 工作区。
pub struct Fixture {
    pub temp: TempDir,
    pub ws: PathBuf,
    pub state_dir: PathBuf,
    pub alpha: PathBuf,
    pub beta: PathBuf,
    pub main: PathBuf,
    pub main_wt: PathBuf,
    pub gamma: PathBuf,
    pub sub_origin: PathBuf,
}

impl Fixture {
    pub fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let ws = temp.join("ws");
        let state_dir = temp.join("state");
        fs::create_dir_all(&ws).expect("create ws");
        fs::create_dir_all(&state_dir).expect("create state dir");
        let sub_origin = temp.join("sub-origin");
        init_repo(&sub_origin);

        // alpha：真实 upstream，ahead=1 / behind=1，dirty=2。
        let alpha = ws.join("alpha");
        init_repo(&alpha);
        let origin_bare = temp.join("origin.git");
        git(
            &temp.path,
            &[
                "init",
                "--bare",
                "-q",
                "-b",
                "main",
                origin_bare.to_str().expect("utf8 bare path"),
            ],
        );
        git(
            &alpha,
            &[
                "remote",
                "add",
                "origin",
                origin_bare.to_str().expect("utf8 origin path"),
            ],
        );
        git(&alpha, &["push", "-q", "-u", "origin", "main"]);
        commit_file(&alpha, "local-ahead.txt", "local\n", "local ahead");
        let clone = temp.join("clone");
        git(
            &temp.path,
            &[
                "clone",
                "-q",
                "-b",
                "main",
                origin_bare.to_str().expect("utf8 bare path"),
                clone.to_str().expect("utf8 clone path"),
            ],
        );
        git(&clone, &["config", "user.email", "test@bosk.local"]);
        git(&clone, &["config", "user.name", "Bosk Test"]);
        git(&clone, &["config", "core.autocrlf", "false"]);
        git(&clone, &["config", "commit.gpgsign", "false"]);
        commit_file(&clone, "remote-ahead.txt", "remote\n", "remote ahead");
        git(&clone, &["push", "-q", "origin", "main"]);
        git(&alpha, &["fetch", "-q", "origin"]);
        fs::write(alpha.join("README.md"), "# modified\n").expect("dirty tracked");
        fs::write(alpha.join("untracked.txt"), "untracked\n").expect("dirty untracked");

        // beta：非默认分支，位于 apps/ 子目录。
        let beta = ws.join("apps").join("beta");
        init_repo(&beta);
        git(&beta, &["switch", "-q", "-c", "feature/x"]);
        commit_file(&beta, "feature.txt", "feature\n", "feature commit");

        // main：带 submodule（libs/sub），并创建 linked worktree main-wt。
        let main = ws.join("main");
        init_repo(&main);
        git(
            &main,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                "../../sub-origin",
                "libs/sub",
            ],
        );
        git(&main, &["commit", "-q", "-m", "add submodule"]);
        let main_wt = ws.join("main-wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                main_wt.to_str().expect("utf8 wt path"),
                "-b",
                "wt-branch",
            ],
        );

        // 嵌套目录仓库 + 仓库内嵌套仓库（停止下探，不应出现）。
        let gamma = ws.join("group").join("deep").join("gamma");
        init_repo(&gamma);
        fs::create_dir_all(gamma.join("inner-repo").join(".git")).expect("inner nested git");

        // bare（默认排除）与剪枝目录内的仓库（不应出现）。
        git(&ws, &["init", "--bare", "-q", "-b", "main", "bare.git"]);
        fs::create_dir_all(ws.join("node_modules").join("pruned-repo").join(".git"))
            .expect("pruned repo");

        Self {
            temp,
            ws,
            state_dir,
            alpha,
            beta,
            main,
            main_wt,
            gamma,
            sub_origin,
        }
    }

    /// 默认测试配置：关闭 watcher（需要 watcher 的测试显式开启）。
    pub fn config(&self) -> WorkspaceHubConfig {
        WorkspaceHubConfig {
            watch_enabled: false,
            status_refresh_min_interval: Duration::from_millis(120),
            ..WorkspaceHubConfig::default()
        }
    }

    pub fn expected_repo_count(&self) -> usize {
        5
    }
}

pub fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(
            start.elapsed() < timeout,
            "等待超时：{what}（已等 {:?}）",
            start.elapsed()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn statuses_all_ready(snapshot: &WorkspaceSnapshot) -> bool {
    snapshot.repos.iter().all(|repo| {
        matches!(
            repo.status.phase,
            RepoStatusPhase::Ready | RepoStatusPhase::Disabled | RepoStatusPhase::Error
        )
    })
}

pub fn wait_hub_repos(hub: &WorkspaceHub, expected: usize, timeout: Duration) -> WorkspaceSnapshot {
    let mut last = hub.snapshot();
    wait_until(&format!("hub ready with {expected} repos"), timeout, || {
        last = hub.snapshot();
        !last.scanning
            && last
                .roots
                .iter()
                .all(|root| root.phase == RootScanPhase::Ready)
            && last.repos.len() == expected
            && !last.status_running
            && last.statuses_pending == 0
            && statuses_all_ready(&last)
    });
    last
}

pub fn find_entry<'a>(
    entries: &'a [ui_workbench::RepoEntry],
    name: &str,
) -> &'a ui_workbench::RepoEntry {
    entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| {
            panic!(
                "缺少仓库 {name}，实际：{:?}",
                entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()
            )
        })
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}
