//! remote 执行器端到端测试（issue #27）：**真实 git + 本地 bare 远端 +
//! 本机回环 HTTP 认证服务**，不 mock 任何 git 行为。
//!
//! 覆盖：
//! - fetch：远端更新、up-to-date、refspec、prune；
//! - push：快进/新分支/set-upstream、非快进被拒（且无 force 途径）、显式
//!   `--force-with-lease`；
//! - pull：ff-only / rebase / merge 三策略、`--rebase --autostash` 实测语义、
//!   冲突分类；
//! - 取消 / 超时：对「挂起不应答」的回环 TCP 服务发起 fetch，取消/超时后
//!   进程树被杀、无残留 git-remote-http 进程；
//! - 凭据：`GIT_TERMINAL_PROMPT=0` 生效（无 provider 快速 AuthFailed）、
//!   `GIT_ASKPASS` 桥 + fake [`CredentialProvider`] 全流程（Basic auth 成功）、
//!   provider 拒答 → AuthFailed；OS keychain 真实存取（Windows）。
//!
//! 每个测试用独立临时目录（进程号 + 时间戳去重），Drop 清理。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use git_engine::remote::{
    AskpassRequest, CredentialProvider, CredentialStore, FetchOptions, GitRemote,
    KeyringCredentialStore, MemoryCredentialStore, ProgressEvent, PullOptions, PullStrategy,
    PushOptions, RemoteError, RemoteEvent, RemoteOutcome, RunOptions,
};
use task_scheduler::CancelToken;

/// 串行化依赖回环 HTTP 服务与系统进程表的测试：避免并行测试的
/// git-remote-http 进程干扰取消/超时测试的残留进程断言。
static HTTP_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_http_tests() -> std::sync::MutexGuard<'static, ()> {
    HTTP_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 独立临时目录；Drop 尽量清理（Windows 下偶有句柄延迟，忽略错误）。
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bosk-remote-e2e-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path.join(rel)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 跑一条 git 夹具命令（失败即 panic 带 stderr）。
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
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
        out.status.success(),
        "git {:?} in {} failed: {}\n{}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git_err(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn write_file(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, content).unwrap();
}

/// 本地路径 → `file://` URL（`file://` 走 git 的 transport 子进程路径，
/// 稳定产出 `--progress` 进度流；纯路径会触发本地优化而不打印进度）。
fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"]).trim().to_string()
}

/// 一个完整的「bare 远端 + 上游工作仓（seed）+ 本地克隆（clone）」夹具。
/// 本地 clone 的 origin 指向 bare；seed 用于模拟「别人的推送」。
struct Fixture {
    _root: TempRoot,
    bare: PathBuf,
    seed: PathBuf,
    local: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = TempRoot::new(tag);
        let bare = root.join("origin.git");
        let seed = root.join("seed");
        let local = root.join("local");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q", "-b", "main"]);
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q"]);
        git(&seed, &["config", "user.email", "seed@test"]);
        git(&seed, &["config", "user.name", "Seed"]);
        // 固定行尾转换，避免宿主全局 core.autocrlf=true 干扰内容断言。
        git(&seed, &["config", "core.autocrlf", "false"]);
        write_file(&seed, "shared.txt", "base\n");
        commit_all(&seed, "base");
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        // 用 --no-hardlinks 避免克隆共享对象库，贴近真实远端。
        git(
            root.path.as_path(),
            &[
                "clone",
                "-q",
                "--no-hardlinks",
                bare.to_str().unwrap(),
                local.to_str().unwrap(),
            ],
        );
        git(&local, &["config", "user.email", "local@test"]);
        git(&local, &["config", "user.name", "Local"]);
        git(&local, &["config", "core.autocrlf", "false"]);
        // origin 走 file:// URL：经 git transport 子进程（带 --progress 进度流）。
        git(&local, &["remote", "set-url", "origin", &file_url(&bare)]);
        Self {
            _root: root,
            bare,
            seed,
            local,
        }
    }

    /// 模拟「别人」在 seed 上提交并推到 bare；返回新提交 oid。
    fn upstream_commit(&self, file: &str, content: &str, message: &str) -> String {
        write_file(&self.seed, file, content);
        let oid = commit_all(&self.seed, message);
        git(&self.seed, &["push", "-q", "origin", "main"]);
        oid
    }

    fn local_commit(&self, file: &str, content: &str, message: &str) -> String {
        write_file(&self.local, file, content);
        commit_all(&self.local, message)
    }

    fn remote(&self) -> GitRemote {
        GitRemote::open(&self.local)
    }
}

fn run_default() -> RunOptions {
    RunOptions {
        timeout: Some(Duration::from_secs(30)),
        ..RunOptions::default()
    }
}

fn noop(_: RemoteEvent) {}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

#[test]
fn fetch_updates_remote_refs_then_up_to_date() {
    let fx = Fixture::new("fetch-ff");
    let upstream = fx.upstream_commit("new.txt", "from upstream\n", "upstream change");

    let mut events: Vec<RemoteEvent> = Vec::new();
    let out = fx
        .remote()
        .fetch(FetchOptions::default(), &run_default(), &mut |e| {
            events.push(e)
        })
        .unwrap();
    assert_eq!(out, RemoteOutcome::Fetched);
    // fetch 摘要行（"* [new branch]" / "abc..def  main -> origin/main"）按 Log 透传。
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RemoteEvent::Log(l) if l.contains("->"))),
        "expected ref update log events, got {events:?}"
    );
    let remote_head = git(&fx.local, &["rev-parse", "origin/main"])
        .trim()
        .to_string();
    assert_eq!(remote_head, upstream);

    let mut second_events = Vec::new();
    let out = fx
        .remote()
        .fetch(FetchOptions::default(), &run_default(), &mut |e| {
            second_events.push(e)
        })
        .unwrap();
    assert_eq!(out, RemoteOutcome::UpToDate);
}

#[test]
fn fetch_refspec_and_prune() {
    let fx = Fixture::new("fetch-prune");
    // 上游建一个临时分支，fetch 后删除，再带 --prune fetch。
    git(&fx.seed, &["checkout", "-q", "-b", "topic"]);
    write_file(&fx.seed, "topic.txt", "topic\n");
    commit_all(&fx.seed, "topic");
    git(&fx.seed, &["push", "-q", "origin", "topic"]);
    git(&fx.seed, &["checkout", "-q", "main"]);

    // 单分支 refspec fetch。
    let out = fx
        .remote()
        .fetch(
            FetchOptions {
                refspec: Some("refs/heads/topic:refs/remotes/origin/topic".into()),
                ..FetchOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Fetched);
    let topic_oid = git(&fx.local, &["rev-parse", "refs/remotes/origin/topic"])
        .trim()
        .to_string();
    assert_eq!(topic_oid.len(), 40);

    // 上游删除分支。
    git(&fx.seed, &["push", "-q", "origin", "--delete", "topic"]);

    // 不带 prune：本地 remote-tracking ref 残留。
    let out = fx
        .remote()
        .fetch(FetchOptions::default(), &run_default(), &mut noop)
        .unwrap();
    assert_eq!(out, RemoteOutcome::UpToDate);
    let (ok, _) = git_err(
        &fx.local,
        &["rev-parse", "--verify", "refs/remotes/origin/topic"],
    );
    assert!(ok, "without prune the stale remote-tracking ref stays");

    // 带 prune：ref 被同步删除。
    let mut events = Vec::new();
    let out = fx
        .remote()
        .fetch(
            FetchOptions {
                prune: true,
                ..FetchOptions::default()
            },
            &run_default(),
            &mut |e| events.push(e),
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Fetched);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RemoteEvent::Log(l) if l.contains("[deleted]"))),
        "prune should report [deleted], got {events:?}"
    );
    let (ok, _) = git_err(
        &fx.local,
        &["rev-parse", "--verify", "refs/remotes/origin/topic"],
    );
    assert!(!ok, "prune removes the stale remote-tracking ref");
}

// ---------------------------------------------------------------------------
// push
// ---------------------------------------------------------------------------

#[test]
fn push_fast_forward_and_up_to_date() {
    let fx = Fixture::new("push-ff");
    let oid = fx.local_commit("local.txt", "local work\n", "local change");

    let out = fx
        .remote()
        .push(
            PushOptions {
                branch: "main".into(),
                ..PushOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Pushed);
    assert_eq!(git(&fx.bare, &["rev-parse", "refs/heads/main"]).trim(), oid);

    let out = fx
        .remote()
        .push(
            PushOptions {
                branch: "main".into(),
                ..PushOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::UpToDate);
}

#[test]
fn push_new_branch_with_set_upstream() {
    let fx = Fixture::new("push-upstream");
    git(&fx.local, &["checkout", "-q", "-b", "feature/x"]);
    let oid = fx.local_commit("feature.txt", "feature\n", "feature commit");

    let out = fx
        .remote()
        .push(
            PushOptions {
                branch: "feature/x".into(),
                set_upstream: true,
                ..PushOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Pushed);
    assert_eq!(
        git(&fx.bare, &["rev-parse", "refs/heads/feature/x"]).trim(),
        oid
    );
    // tracking 配置建立。
    let merge_ref = git(&fx.local, &["config", "branch.feature/x.merge"]);
    assert_eq!(merge_ref.trim(), "refs/heads/feature/x");
    assert_eq!(
        git(&fx.local, &["config", "branch.feature/x.remote"]).trim(),
        "origin"
    );
}

#[test]
fn push_rejected_when_non_fast_forward_and_never_force() {
    let fx = Fixture::new("push-reject");
    // 别人先推了一个提交，本地也有分叉提交。
    let upstream = fx.upstream_commit("other.txt", "other\n", "other change");
    fx.local_commit("mine.txt", "mine\n", "local change");
    let local_head = git(&fx.local, &["rev-parse", "HEAD"]).trim().to_string();

    let opts = PushOptions {
        branch: "main".into(),
        ..PushOptions::default()
    };
    // 契约：任何缺省 argv 都不含 --force / --force-with-lease。
    let plan = fx.remote().plan_push(&opts);
    assert!(
        !plan
            .iter()
            .any(|a| a == "--force" || a.starts_with("--force-with-lease"))
    );
    assert_eq!(plan.first().map(String::as_str), Some("git"));

    let mut events = Vec::new();
    let out = fx
        .remote()
        .push(opts, &run_default(), &mut |e| events.push(e))
        .unwrap();
    match out {
        RemoteOutcome::Rejected { message } => {
            assert!(
                message.contains("non-fast-forward") || message.contains("rejected"),
                "{message}"
            );
        }
        other => panic!("want Rejected, got {other:?}"),
    }
    // 远端未被改动，本地 HEAD 未变。
    assert_eq!(
        git(&fx.bare, &["rev-parse", "refs/heads/main"]).trim(),
        upstream
    );
    assert_eq!(git(&fx.local, &["rev-parse", "HEAD"]).trim(), local_head);
}

#[test]
fn push_force_with_lease_only_when_explicit() {
    let fx = Fixture::new("push-fwl");
    fx.upstream_commit("other.txt", "other\n", "other change");
    let local = fx.local_commit("mine.txt", "mine\n", "local change");

    // 显式开启后：stale lease（本地对 origin/main 的认知仍是最新 fetch 的
    // 状态？注意：未 fetch，所以本地 origin/main 还是旧 oid → lease 基于
    // 旧值，与远端当前值不符 → 仍被拒！先 fetch 建立正确认知再带 lease 推。
    fx.remote()
        .fetch(FetchOptions::default(), &run_default(), &mut noop)
        .unwrap();
    // fetch 之后 origin/main == upstream；本地的 lease 基于它，但远端==该值，
    // 所以 force-with-lease 会成功覆盖远端。
    let opts = PushOptions {
        branch: "main".into(),
        force_with_lease: true,
        ..PushOptions::default()
    };
    let plan = fx.remote().plan_push(&opts);
    assert!(plan.contains(&"--force-with-lease".to_string()));
    assert!(!plan.contains(&"--force".to_string()));

    let out = fx.remote().push(opts, &run_default(), &mut noop).unwrap();
    assert_eq!(out, RemoteOutcome::Pushed);
    assert_eq!(
        git(&fx.bare, &["rev-parse", "refs/heads/main"]).trim(),
        local
    );
}

#[test]
fn push_force_with_lease_still_rejected_when_remote_moved() {
    let fx = Fixture::new("push-fwl-stale");
    fx.upstream_commit("other.txt", "other\n", "other change");
    fx.local_commit("mine.txt", "mine\n", "local change");

    // 未 fetch：本地 origin/main 是旧 oid，lease 与远端当前值不符 → stale 拒绝。
    let out = fx
        .remote()
        .push(
            PushOptions {
                branch: "main".into(),
                force_with_lease: true,
                ..PushOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert!(
        matches!(out, RemoteOutcome::Rejected { .. }),
        "stale lease must be rejected: {out:?}"
    );
}

// ---------------------------------------------------------------------------
// pull 三策略 + autostash 实测
// ---------------------------------------------------------------------------

#[test]
fn pull_ff_only_fast_forwards_and_rejects_diverged() {
    let fx = Fixture::new("pull-ff");
    let upstream = fx.upstream_commit("up.txt", "up\n", "upstream");

    // 快进。
    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::FfOnly,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::FastForward);
    assert_eq!(git(&fx.local, &["rev-parse", "HEAD"]).trim(), upstream);

    // 已是最新。
    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::FfOnly,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::UpToDate);

    // 分叉 → ff-only 被拒（outcome=Rejected，且 HEAD 不动）。
    fx.upstream_commit("up2.txt", "up2\n", "upstream 2");
    let local = fx.local_commit("mine.txt", "mine\n", "local");
    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::FfOnly,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert!(matches!(out, RemoteOutcome::Rejected { .. }), "got {out:?}");
    assert_eq!(git(&fx.local, &["rev-parse", "HEAD"]).trim(), local);
}

#[test]
fn pull_rebase_replays_local_commits() {
    let fx = Fixture::new("pull-rebase");
    let upstream = fx.upstream_commit("up.txt", "up\n", "upstream");
    let local = fx.local_commit("mine.txt", "mine\n", "local");

    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::Rebase,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Rebased);
    // 线性历史：新 HEAD 父 == upstream；本地提交被重放（新 oid）。
    let parents = git(&fx.local, &["rev-list", "--parents", "-1", "HEAD"]);
    let mut it = parents.split_whitespace();
    it.next();
    let parent = it.next().expect("parent");
    assert_eq!(parent, upstream);
    let new_head = git(&fx.local, &["rev-parse", "HEAD"]).trim().to_string();
    assert_ne!(new_head, local, "rebase rewrites the local commit");
    assert_eq!(
        std::fs::read_to_string(fx.local.join("mine.txt")).unwrap(),
        "mine\n"
    );
    assert_eq!(
        std::fs::read_to_string(fx.local.join("up.txt")).unwrap(),
        "up\n"
    );
}

#[test]
fn pull_merge_creates_merge_commit() {
    let fx = Fixture::new("pull-merge");
    fx.upstream_commit("up.txt", "up\n", "upstream");
    fx.local_commit("mine.txt", "mine\n", "local");

    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::Merge,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Merged);
    let parents = git(&fx.local, &["rev-list", "--parents", "-1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "merge commit has 2 parents: {parents}"
    );
    assert_eq!(
        std::fs::read_to_string(fx.local.join("up.txt")).unwrap(),
        "up\n"
    );
    assert_eq!(
        std::fs::read_to_string(fx.local.join("mine.txt")).unwrap(),
        "mine\n"
    );
}

#[test]
fn pull_conflict_is_classified_and_left_for_user() {
    let fx = Fixture::new("pull-conflict");
    fx.upstream_commit("shared.txt", "upstream version\n", "upstream edit");
    fx.local_commit("shared.txt", "local version\n", "local edit");

    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::Merge,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    match out {
        RemoteOutcome::Conflict { message } => assert!(message.contains("CONFLICT"), "{message}"),
        other => panic!("want Conflict, got {other:?}"),
    }
    // 冲突留在 index 里等用户解决（不自动 add/commit/continue）。
    let unmerged = git(&fx.local, &["ls-files", "-u"]);
    assert!(!unmerged.trim().is_empty(), "unmerged entries expected");
}

#[test]
fn pull_rebase_autostash_semantics_verified() {
    // 实测题：--rebase --autostash 的语义（plan §10.5 要求实测后决定默认）。
    // 场景：远端有新提交；本地有分叉提交 + 未提交的工作区改动。
    let fx = Fixture::new("pull-autostash");
    let upstream = fx.upstream_commit("up.txt", "up\n", "upstream");
    fx.local_commit("mine.txt", "mine\n", "local");
    // 未提交改动（已跟踪文件）。
    std::fs::write(fx.local.join("shared.txt"), "dirty local edit\n").unwrap();

    // 1) autostash=false（默认）：git 拒绝 rebase，工作区改动原样保留。
    let out = fx.remote().pull(
        PullOptions {
            strategy: PullStrategy::Rebase,
            autostash: false,
            ..PullOptions::default()
        },
        &run_default(),
        &mut noop,
    );
    match out {
        Err(RemoteError::Git { message, .. }) => {
            assert!(
                message.contains("unstaged changes") || message.contains("cannot rebase"),
                "unexpected message: {message}"
            );
        }
        other => panic!("want Git error for dirty rebase without autostash, got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fx.local.join("shared.txt")).unwrap(),
        "dirty local edit\n"
    );

    // 2) autostash=true：rebase 成功，未提交改动原封不动回到工作区。
    let mut saw_progress = false;
    let out = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::Rebase,
                autostash: true,
                ..PullOptions::default()
            },
            &run_default(),
            &mut |e| {
                if matches!(e, RemoteEvent::Progress(_)) {
                    saw_progress = true;
                }
            },
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Rebased);
    assert_eq!(
        std::fs::read_to_string(fx.local.join("shared.txt")).unwrap(),
        "dirty local edit\n",
        "autostash restores the dirty working tree edit"
    );
    // rebase 已完成：HEAD 线性跟随 upstream，未提交改动仍在 working tree。
    let parents = git(&fx.local, &["rev-list", "--parents", "-1", "HEAD"]);
    let mut it = parents.split_whitespace();
    it.next();
    assert_eq!(it.next().unwrap(), upstream);
    let status = git(&fx.local, &["status", "--porcelain"]);
    assert!(
        status.contains("shared.txt"),
        "dirty file still reported: {status}"
    );
    // 记录实测：本地传输下 --progress 至少会感知到事件流（进度或日志）。
    let _ = saw_progress;
}

// ---------------------------------------------------------------------------
// 取消 / 超时（挂起回环服务 + 进程树清理）
// ---------------------------------------------------------------------------

/// 接受 TCP 连接后永不应答的「黑洞」git HTTP 端点：git fetch 会卡在等响应。
struct StallServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StallServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stall server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = thread::spawn(move || {
            let mut held: Vec<TcpStream> = Vec::new();
            while !stop_thread.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream), // 不读不写：永远挂住
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
            drop(held);
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/repo.git", self.addr)
    }
}

impl Drop for StallServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 统计本机残留的 git 网络 helper 进程数（Windows: tasklist；Unix: pgrep）。
fn leftover_remote_helpers() -> usize {
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FO", "CSV", "/NH"])
            .output()
            .expect("tasklist");
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter(|l| {
                let lower = l.to_ascii_lowercase();
                lower.contains("\"git-remote-http") || lower.contains("\"git-remote-https")
            })
            .count()
    }
    #[cfg(unix)]
    {
        let out = Command::new("sh")
            .args(["-c", "ps -eo args | grep -c '[g]it-remote-http' || true"])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<usize>()
            .unwrap_or(0)
    }
}

/// 在临时仓库里配置一个指向挂起 HTTP 服务的 origin。
fn stalled_repo(tag: &str, url: &str) -> (TempRoot, PathBuf) {
    let root = TempRoot::new(tag);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "t@t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["remote", "add", "origin", url]);
    (root, repo)
}

#[test]
fn cancel_running_fetch_kills_process_tree_without_leftovers() {
    let _guard = lock_http_tests();
    let server = StallServer::start();
    let (_root, repo) = stalled_repo("cancel", &server.url());
    // 隔离系统 credential helper（GCM 探测会引入长时间等待，与取消语义无关）。
    let remote = GitRemote::open(&repo).with_extra_config("credential.helper", "");

    let before = leftover_remote_helpers();
    let token = CancelToken::new();
    let run = RunOptions {
        cancel: token.clone(),
        timeout: Some(Duration::from_secs(30)),
        ..RunOptions::default()
    };
    let canceller = token.clone();
    let handle = thread::spawn(move || {
        let started = Instant::now();
        let out = remote.fetch(FetchOptions::default(), &run, &mut |_| {});
        (out, started.elapsed())
    });
    // 200ms 后触发取消（此时 git 已在等挂起响应）。
    thread::sleep(Duration::from_millis(200));
    canceller.cancel();
    let (out, elapsed) = handle.join().expect("fetch thread");
    assert_eq!(
        out,
        Err(RemoteError::Cancelled),
        "cancel must map to Cancelled"
    );
    assert!(
        elapsed >= Duration::from_millis(150),
        "fetch should have been in-flight: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancel should be prompt, took {elapsed:?}"
    );

    // 进程树被杀：等一小会儿让 OS 回收句柄后，无残留 git-remote-http helper。
    let mut leftover = leftover_remote_helpers();
    let deadline = Instant::now() + Duration::from_secs(3);
    while leftover > before && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        leftover = leftover_remote_helpers();
    }
    assert!(
        leftover <= before,
        "leftover git-remote-http helpers: before={before} after={leftover}"
    );
}

#[test]
fn timeout_kills_process_tree_and_reports_timeout() {
    let _guard = lock_http_tests();
    let server = StallServer::start();
    let (_root, repo) = stalled_repo("timeout", &server.url());
    let remote = GitRemote::open(&repo).with_extra_config("credential.helper", "");
    let before = leftover_remote_helpers();

    let run = RunOptions {
        timeout: Some(Duration::from_millis(350)),
        ..RunOptions::default()
    };
    let started = Instant::now();
    let out = remote.fetch(FetchOptions::default(), &run, &mut |_| {});
    let elapsed = started.elapsed();
    match out {
        Err(RemoteError::Timeout { timeout }) => assert_eq!(timeout, Duration::from_millis(350)),
        other => panic!("want Timeout, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout should be prompt: {elapsed:?}"
    );

    let mut leftover = leftover_remote_helpers();
    let deadline = Instant::now() + Duration::from_secs(3);
    while leftover > before && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        leftover = leftover_remote_helpers();
    }
    assert!(
        leftover <= before,
        "leftover helpers: before={before} after={leftover}"
    );
}

#[test]
fn pre_cancelled_token_fails_fast_without_spawning() {
    let fx = Fixture::new("precancel");
    let token = CancelToken::new();
    token.cancel();
    let run = RunOptions {
        cancel: token,
        ..RunOptions::default()
    };
    let started = Instant::now();
    let out = fx.remote().fetch(FetchOptions::default(), &run, &mut noop);
    assert_eq!(out, Err(RemoteError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));
}

// ---------------------------------------------------------------------------
// 凭据：本地回环 HTTP 认证服务（dumb protocol）+ GIT_ASKPASS 桥
// ---------------------------------------------------------------------------

const AUTH_USER: &str = "bosk-user";
const AUTH_PASS: &str = "s3cr3t-token-XYZ";

/// 极简 base64（Basic 认证头；测试自足，不引新依赖）。
fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 回环 HTTP 服务：对 `<bare>` 提供 dumb-protocol 静态文件；所有请求要求
/// HTTP Basic 认证（user/pass 由测试指定）。记录收到的认证头以便断言。
struct AuthHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// 每个请求的 (path, authorization header or empty)。
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl AuthHttpServer {
    fn start(bare: &Path, user: &str, pass: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let root = bare.to_path_buf();
        let want = format!("Basic {}", base64(format!("{user}:{pass}").as_bytes()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        let thread = thread::spawn(move || {
            while !stop_thread.load(Ordering::Acquire) {
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                handle_auth_conn(stream, &root, &want, &seen_thread);
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
            seen,
        }
    }

    fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for AuthHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn handle_auth_conn(
    mut stream: TcpStream,
    root: &Path,
    want_auth: &str,
    seen: &Mutex<Vec<(String, String)>>,
) {
    use std::time::Duration as D;
    // Winsock 上非阻塞监听 socket 的 accept 产物继承非阻塞：先切回阻塞，
    // 否则首个 read 可能 WouldBlock 直接关连接（客户端见 Connection aborted）。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(D::from_secs(5)));
    let _ = stream.set_write_timeout(Some(D::from_secs(5)));
    // 读请求头（到 \r\n\r\n）。
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");
    let mut auth = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("authorization")
        {
            auth = value.trim().to_string();
        }
    }
    seen.lock().unwrap().push((path.to_string(), auth.clone()));
    if auth != want_auth {
        let body = "Unauthorized";
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"bosk-test\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }
    // 认证通过：把 path 映射到 bare 目录内的文件（拒绝 .. 与绝对段）。
    let rel = path.trim_start_matches('/');
    let safe = !rel.is_empty()
        && !rel
            .split('/')
            .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
        && !rel.contains('\\');
    let file = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
    if safe && file.is_file() {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = stream.write_all(head.as_bytes());
        if method != "HEAD" {
            let _ = stream.write_all(&bytes);
        }
    } else {
        let body = "not found";
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 用 dumb HTTP 可服务的 bare 仓库（`git update-server-info` 生成
/// `info/refs`）。返回 (TempRoot, bare 路径, 该 bare 上的 main oid)。
fn http_fixture(tag: &str) -> (TempRoot, PathBuf, String) {
    let root = TempRoot::new(tag);
    let bare = root.join("remote.git");
    let seed = root.join("seed");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-q", "-b", "main"]);
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q"]);
    git(&seed, &["config", "user.email", "seed@test"]);
    git(&seed, &["config", "user.name", "Seed"]);
    write_file(&seed, "readme.txt", "over http\n");
    let oid = commit_all(&seed, "http base");
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "-q", "origin", "main"]);
    // 关键：静态 dumb-protocol 元数据（info/refs / objects/info/packs）。
    git(&bare, &["update-server-info"]);
    (root, bare, oid)
}

/// 本地 HTTP 客户端仓库（无提交，只挂 origin URL）。
fn http_client_repo(root: &TempRoot, url: &str) -> PathBuf {
    let repo = root.join("client");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "client@test"]);
    git(&repo, &["config", "user.name", "Client"]);
    git(&repo, &["remote", "add", "origin", url]);
    repo
}

/// fake provider：按 prompt 类型回答用户名/密码，并记录全部请求。
struct FakeProvider {
    username: Option<String>,
    password: Option<String>,
    seen: Arc<Mutex<Vec<AskpassRequest>>>,
}

impl FakeProvider {
    fn new(
        username: Option<&str>,
        password: Option<&str>,
    ) -> (Arc<Self>, Arc<Mutex<Vec<AskpassRequest>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(Self {
            username: username.map(str::to_string),
            password: password.map(str::to_string),
            seen: seen.clone(),
        });
        (provider, seen)
    }
}

impl CredentialProvider for FakeProvider {
    fn answer(&self, request: &AskpassRequest) -> Option<String> {
        self.seen.lock().unwrap().push(request.clone());
        if request.is_secret {
            self.password.clone()
        } else {
            self.username.clone()
        }
    }
}

#[test]
fn terminal_prompt_disabled_fails_fast_as_auth_failed() {
    let _guard = lock_http_tests();
    let (_root, bare, _oid) = http_fixture("http-noprovider");
    let server = AuthHttpServer::start(&bare, AUTH_USER, AUTH_PASS);
    let repo = http_client_repo(&_root, &server.url());
    // 清空 credential helper（系统 GCM 会尝试 GUI 交互，属用户配置行为，
    // 不是本测试要验证的 GIT_TERMINAL_PROMPT/GIT_ASKPASS 路径）。
    let remote = GitRemote::open(&repo).with_extra_config("credential.helper", "");

    let started = Instant::now();
    let out = remote.fetch(FetchOptions::default(), &run_default(), &mut noop);
    let elapsed = started.elapsed();
    match out {
        Ok(RemoteOutcome::AuthFailed { message }) => {
            // GIT_TERMINAL_PROMPT=0 生效：git 不再尝试终端提示，直接以
            // "terminal prompts disabled" 失败（无 askpass 时）。
            assert!(
                message.contains("terminal prompts disabled")
                    || message.contains("could not read Username"),
                "message should carry the non-interactive failure: {message}"
            );
        }
        other => panic!("want AuthFailed (terminal prompts disabled), got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(10),
        "must fail fast, not hang: {elapsed:?}"
    );
    // 至少发生过一次未认证 / 认证失败请求（证明真打到了 HTTP 服务）。
    assert!(!server.requests().is_empty());
}

#[test]
fn askpass_bridge_with_fake_provider_authenticates_http_fetch() {
    let _guard = lock_http_tests();
    let (_root, bare, oid) = http_fixture("http-askpass");
    let server = AuthHttpServer::start(&bare, AUTH_USER, AUTH_PASS);
    let repo = http_client_repo(&_root, &server.url());
    let (provider, seen) = FakeProvider::new(Some(AUTH_USER), Some(AUTH_PASS));
    let remote = GitRemote::open(&repo)
        .with_extra_config("credential.helper", "")
        .with_credential_provider(provider);

    let mut events: Vec<RemoteEvent> = Vec::new();
    let out = remote
        .fetch(FetchOptions::default(), &run_default(), &mut |e| {
            events.push(e)
        })
        .unwrap();
    assert_eq!(
        out,
        RemoteOutcome::Fetched,
        "authenticated dumb-http fetch should succeed"
    );
    // 远端 ref 已取回且指向 bare 的 main。
    let fetched = git(&repo, &["rev-parse", "refs/remotes/origin/main"])
        .trim()
        .to_string();
    assert_eq!(fetched, oid);
    // provider 收到了 git 的 askpass 询问（Username + Password），密码类被
    // 标记 is_secret，提示文本可展示。
    let prompts = seen.lock().unwrap().clone();
    assert!(
        prompts
            .iter()
            .any(|r| r.prompt.contains("Username") && !r.is_secret),
        "{prompts:?}"
    );
    assert!(
        prompts
            .iter()
            .any(|r| r.prompt.contains("Password") && r.is_secret),
        "{prompts:?}"
    );
    // 服务端确实收到了带凭据的请求（Basic 头由 git 经 curl 协商发出）。
    let authed: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|(_, auth)| auth.starts_with("Basic "))
        .collect();
    assert!(
        !authed.is_empty(),
        "expected an authenticated request: {:?}",
        server.requests()
    );
    // 事件流里出现 fetch 摘要（Log）。
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RemoteEvent::Log(l) if l.contains("origin/main"))),
        "{events:?}"
    );
}

#[test]
fn askpass_provider_decline_yields_auth_failed_without_secret_leak() {
    let _guard = lock_http_tests();
    let (_root, bare, _oid) = http_fixture("http-decline");
    let server = AuthHttpServer::start(&bare, AUTH_USER, AUTH_PASS);
    let repo = http_client_repo(&_root, &server.url());
    // provider 拒答（用户关掉弹窗）：git 收空串 → 认证失败收尾，不挂起。
    let (provider, seen) = FakeProvider::new(None, None);
    let remote = GitRemote::open(&repo)
        .with_extra_config("credential.helper", "")
        .with_credential_provider(provider);

    let started = Instant::now();
    let mut decline_events: Vec<RemoteEvent> = Vec::new();
    let out = remote.fetch(FetchOptions::default(), &run_default(), &mut |e| {
        decline_events.push(e)
    });
    let elapsed = started.elapsed();
    match out {
        Ok(RemoteOutcome::AuthFailed { message }) => {
            assert!(
                !message.contains(AUTH_PASS),
                "password must never appear in messages: {message}"
            );
            assert!(
                !message.contains("s3cr3t"),
                "password must never appear in messages: {message}"
            );
        }
        other => panic!("want AuthFailed after provider decline, got {other:?}"),
    }
    assert!(
        !seen.lock().unwrap().is_empty(),
        "provider should have been asked"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "decline must not hang: {elapsed:?}"
    );
}

#[test]
fn fetch_over_http_emits_log_events_and_auth_still_works() {
    let _guard = lock_http_tests();
    // HTTP dumb 协议下是否打印对象进度行取决于传输实现；这里只断言事件
    // 流非空且结构化字段自洽（结构化进度的确定性断言走 file:// 测试）。
    let (_root, bare, oid) = http_fixture("http-progress");
    let server = AuthHttpServer::start(&bare, AUTH_USER, AUTH_PASS);
    let repo = http_client_repo(&_root, &server.url());
    let (provider, _seen) = FakeProvider::new(Some(AUTH_USER), Some(AUTH_PASS));
    let remote = GitRemote::open(&repo)
        .with_extra_config("credential.helper", "")
        .with_credential_provider(provider);

    let mut events: Vec<RemoteEvent> = Vec::new();
    let out = remote
        .fetch(FetchOptions::default(), &run_default(), &mut |e| {
            events.push(e)
        })
        .unwrap();
    assert_eq!(out, RemoteOutcome::Fetched);
    assert_eq!(
        git(&repo, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        oid
    );
    let logs = events
        .iter()
        .filter(|e| matches!(e, RemoteEvent::Log(_)))
        .count();
    assert!(logs > 0, "expected raw log passthrough events: {events:?}");
    for p in events.iter().filter_map(|e| match e {
        RemoteEvent::Progress(p) => Some(p),
        _ => None,
    }) {
        if let Some(pct) = p.percent {
            assert!(pct <= 100, "percent out of range: {p:?}");
        }
        if let (Some(d), Some(t)) = (p.done, p.total) {
            assert!(d <= t, "done > total: {p:?}");
        }
    }
}

#[test]
fn fetch_and_push_emit_structured_progress_events_over_file_transport() {
    // file:// 走 git transport 子进程，stderr 产出完整的 --progress 流
    // （含 \r 重写与 remote: 前缀），断言解析成结构化 ProgressEvent。
    let fx = Fixture::new("progress-file");
    let oid = fx.upstream_commit("p.txt", "progress\n", "upstream for progress");

    let mut fetch_events: Vec<RemoteEvent> = Vec::new();
    let out = fx
        .remote()
        .fetch(FetchOptions::default(), &run_default(), &mut |e| {
            fetch_events.push(e)
        })
        .unwrap();
    assert_eq!(out, RemoteOutcome::Fetched);
    assert_eq!(
        git(&fx.local, &["rev-parse", "refs/remotes/origin/main"]).trim(),
        oid
    );

    let fetch_progress: Vec<ProgressEvent> = fetch_events
        .iter()
        .filter_map(|e| match e {
            RemoteEvent::Progress(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    assert!(
        fetch_progress.iter().any(|p| matches!(
            p.phase,
            git_engine::remote::ProgressPhase::Counting
        ) && p.total.is_some()),
        "expected structured Counting progress from remote side: {fetch_progress:?}"
    );
    assert!(
        fetch_progress.iter().any(|p| p.raw.starts_with("remote:")),
        "remote-prefixed lines parse into progress with raw preserved"
    );
    assert!(
        fetch_progress
            .iter()
            .any(|p| p.finished && p.percent == Some(100)),
        "a completed 100% phase line should appear: {fetch_progress:?}"
    );
    // 未知行（From <url> / ref 更新行）按 Log 透传。
    assert!(
        fetch_events
            .iter()
            .any(|e| matches!(e, RemoteEvent::Log(l) if l.starts_with("From "))),
        "From line should be a log event: {fetch_events:?}"
    );

    // 先把本地 main 快进到 origin/main（否则本地新提交与远端分叉会 non-ff 被拒）。
    let pulled = fx
        .remote()
        .pull(
            PullOptions {
                strategy: PullStrategy::FfOnly,
                ..PullOptions::default()
            },
            &run_default(),
            &mut noop,
        )
        .unwrap();
    assert_eq!(pulled, RemoteOutcome::FastForward);
    // push：本地新提交，push 时 git 计算 pack，stderr 有 Enumerating/Counting/
    // Compressing/Writing/Total 进度。
    fx.local_commit("push-progress.txt", "x\n", "for push progress");
    let mut push_events: Vec<RemoteEvent> = Vec::new();
    let out = fx
        .remote()
        .push(
            PushOptions {
                branch: "main".into(),
                ..PushOptions::default()
            },
            &run_default(),
            &mut |e| push_events.push(e),
        )
        .unwrap();
    assert_eq!(out, RemoteOutcome::Pushed);
    let push_progress: Vec<ProgressEvent> = push_events
        .iter()
        .filter_map(|e| match e {
            RemoteEvent::Progress(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    use git_engine::remote::ProgressPhase;
    assert!(
        push_progress
            .iter()
            .any(|p| p.phase == ProgressPhase::Writing),
        "push should stream Writing objects progress: {push_progress:?}"
    );
    assert!(
        push_progress
            .iter()
            .any(|p| p.phase == ProgressPhase::Compressing),
        "push should stream Compressing objects progress: {push_progress:?}"
    );
    assert!(
        push_progress
            .iter()
            .any(|p| p.phase == ProgressPhase::Total && p.done.is_some()),
        "Total summary line should parse: {push_progress:?}"
    );
    assert!(
        push_progress.iter().any(|p| p.throughput.is_some()),
        "Writing objects line carries throughput: {push_progress:?}"
    );
}

// ---------------------------------------------------------------------------
// 凭据存储：内存抽象 + 真实 OS keychain
// ---------------------------------------------------------------------------

#[test]
fn memory_credential_store_is_usable_as_trait_object() {
    let store: Box<dyn CredentialStore> = Box::new(MemoryCredentialStore::new());
    assert_eq!(store.load("bosk.test", "alice").unwrap(), None);
    store.save("bosk.test", "alice", "token-123").unwrap();
    assert_eq!(
        store.load("bosk.test", "alice").unwrap().as_deref(),
        Some("token-123")
    );
    store.delete("bosk.test", "alice").unwrap();
    assert_eq!(store.load("bosk.test", "alice").unwrap(), None);
    // 错误展示不包含 secret（结构上无 secret 字段）。
    let err = git_engine::remote::CredentialStoreError {
        backend: "backend down".into(),
    };
    assert!(err.to_string().contains("backend down"));
}

/// 真实 OS keychain 往返（写入 → 读取 → 删除）。Windows 用 Credential
/// Manager；三平台 keyring 4.2 default 组合均有后端。条目名带 pid+时间戳，
/// 测试结束即删除，避免污染用户 keychain。
#[test]
fn keyring_store_roundtrip_real_os_keychain() {
    // 无头 Linux（如 GitHub ubuntu-latest）没有 D-Bus session / Secret Service；
    // 仅在有 session bus 的 Linux 桌面与 Windows/macOS 上做真实 keychain 往返。
    #[cfg(target_os = "linux")]
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!(
            "skip keyring_store_roundtrip_real_os_keychain: DBUS_SESSION_BUS_ADDRESS not set (headless Linux)"
        );
        return;
    }
    let store = KeyringCredentialStore::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let service = format!("bosk.remote.test.{}", std::process::id());
    let account = format!("roundtrip-{nanos}");
    assert_eq!(
        store.load(&service, &account).unwrap(),
        None,
        "unique account starts empty"
    );
    store.save(&service, &account, "keyring-token-ok").unwrap();
    assert_eq!(
        store.load(&service, &account).unwrap().as_deref(),
        Some("keyring-token-ok")
    );
    store.delete(&service, &account).unwrap();
    store.delete(&service, &account).unwrap(); // 幂等删除
    assert_eq!(store.load(&service, &account).unwrap(), None);
}
