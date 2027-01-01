//! GitEngine 正式 API 集成测试（issue #10）：
//! open / HEAD / refs（本地+远程+标签含 peeled）/ commit 详情 / tree 条目 /
//! blob（大小上限、二进制嗅探、按路径）/ generation cutoff（含无图 fallback）/
//! since 时间截断 / 取消语义（显式 cancel 与接收端断开）/ sha256 拒绝。

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use git_engine::{
    BlobOptions, CommitGraphInfo, CommitQuery, DrainEvent, DrainOutcome, EngineErrorKind,
    GitEngine, Oid, open,
};

/// 夹具：临时 git 仓库 + 确定性递增时间（n 决定时间戳）。
struct Fixture {
    path: std::path::PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-git-engine-api-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        Fixture { path }
    }

    fn commit(&self, n: usize, message: &str) {
        let file = format!("f{n}.txt");
        std::fs::write(self.path.join(&file), format!("content {n}\n")).expect("write file");
        let ts = 1_700_000_000i64 + n as i64 * 60;
        let date = format!("{ts} +0000");
        let add = self
            .raw(&[
                ("GIT_AUTHOR_DATE", date.as_str()),
                ("GIT_COMMITTER_DATE", date.as_str()),
            ])
            .args(["add", "."])
            .output()
            .expect("git add");
        assert!(
            add.status.success(),
            "git add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        let out = self
            .raw(&[
                ("GIT_AUTHOR_DATE", date.as_str()),
                ("GIT_COMMITTER_DATE", date.as_str()),
            ])
            .args(["commit", "-m", message])
            .output()
            .expect("git commit");
        assert!(
            out.status.success(),
            "git commit {message} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_empty(&self, n: usize, message: &str) {
        let ts = 1_700_000_000i64 + n as i64 * 60;
        let date = format!("{ts} +0000");
        let out = self
            .raw(&[
                ("GIT_AUTHOR_DATE", date.as_str()),
                ("GIT_COMMITTER_DATE", date.as_str()),
            ])
            .args(["commit", "--allow-empty", "-m", message])
            .output()
            .expect("git commit --allow-empty");
        assert!(
            out.status.success(),
            "git commit {message} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// 用一次 `git fast-import` 快速灌入 `count` 个线性提交，供流式取消
    /// 测试使用足够长的历史，避免快机器上生产线程在 cancel 前就跑完。
    fn seed_fast_history(&self, count: usize) {
        use std::io::Write as _;
        let mut stream = String::new();
        for i in 1..=count {
            let ts = 1_700_000_000i64 + i as i64 * 60;
            let message = format!("c{i}");
            let content = format!("{i}\n");
            stream.push_str("commit refs/heads/main\n");
            stream.push_str(&format!("mark :{i}\n"));
            stream.push_str(&format!(
                "author Bosk Test <test@bosk.local> {ts} +0000\n\
                 committer Bosk Test <test@bosk.local> {ts} +0000\n"
            ));
            stream.push_str(&format!("data {}\n{}\n", message.len(), message));
            stream.push_str("M 100644 inline f.txt\n");
            stream.push_str(&format!("data {}\n{}", content.len(), content));
        }
        let mut child = self
            .raw(&[])
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn git fast-import");
        child
            .stdin
            .take()
            .expect("fast-import stdin")
            .write_all(stream.as_bytes())
            .expect("write fast-import stream");
        let out = child.wait_with_output().expect("wait git fast-import");
        assert!(
            out.status.success(),
            "git fast-import failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn raw(&self, envs: &[(&str, &str)]) -> Command {
        let mut c = Command::new("git");
        c.current_dir(&self.path);
        for (k, v) in envs {
            c.env(k, v);
        }
        c
    }

    fn engine(&self) -> git_engine::GixEngine {
        open(&self.path).expect("open fixture repo")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rev_list(repo: &Path, args: &[&str]) -> Vec<String> {
    let out = Command::new("git")
        .args(["rev-list"])
        .args(args)
        .arg("HEAD")
        .current_dir(repo)
        .output()
        .expect("spawn git rev-list");
    assert!(out.status.success(), "rev-list failed");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 同步读完整流；返回 (rows, Done(total, cutoff_applied))。
fn read_all_with_done(
    engine: &dyn GitEngine,
    query: CommitQuery,
) -> (Vec<git_engine::CommitRow>, Option<(usize, bool)>) {
    let stream = engine.stream_commits(query).expect("stream_commits");
    let mut rows = Vec::new();
    let mut done = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match git_engine::drain_available(&stream, |event| match event {
            DrainEvent::Batch {
                start_index,
                rows: batch,
            } => {
                assert_eq!(start_index, rows.len(), "批次必须连续无重叠");
                rows.extend(batch);
            }
            DrainEvent::Done {
                total,
                cutoff_applied,
                ..
            } => done = Some((total, cutoff_applied)),
        }) {
            DrainOutcome::Finished => break,
            DrainOutcome::Failed(msg) => panic!("engine failed: {msg}"),
            DrainOutcome::Pending => {
                assert!(Instant::now() < deadline, "engine reader timeout");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    (rows, done)
}

// ---------------------------------------------------------------------------
// open / 空 repo
// ---------------------------------------------------------------------------

#[test]
fn open_errors_for_missing_repo() {
    let missing = std::env::temp_dir().join(format!("bosk-no-repo-{}", std::process::id()));
    let err = open(&missing).expect_err("should fail");
    assert_eq!(err.kind, EngineErrorKind::RepoOpen);
    assert!(
        err.to_string().contains("discover repo"),
        "错误应带上下文: {err}"
    );
}

#[test]
fn empty_repo_reports_unborn_head_and_empty_stream() {
    let f = Fixture::new("unborn");
    let engine = f.engine();
    let info = engine.repo_info();
    assert_eq!(info.commit_graph, CommitGraphInfo::Absent);
    let head = engine.resolve_head().expect("resolve_head");
    assert!(head.unborn, "fresh init 应是 unborn");
    assert_eq!(head.commit, None);
    assert_eq!(head.branch.as_deref(), Some("main"));
    assert!(!head.detached);

    let refs = engine.list_refs().expect("list_refs");
    assert!(refs.is_empty(), "空仓库无 refs");

    let (rows, done) = read_all_with_done(&engine, CommitQuery::default());
    assert!(rows.is_empty());
    assert_eq!(done, Some((0, false)), "unborn HEAD → 空流");
}

// ---------------------------------------------------------------------------
// head / refs / 详情
// ---------------------------------------------------------------------------

#[test]
fn head_refs_and_details_roundtrip() {
    let f = Fixture::new("refs");
    f.commit(1, "root commit");
    f.commit(2, "second commit\n\nbody line 1\nbody line 2\n");
    git(&f.path, &["checkout", "-q", "-b", "feat"]);
    f.commit(3, "feat commit");
    git(&f.path, &["checkout", "-q", "main"]);
    // annotated tag 指向 feat tip；轻量 tag 指向 root。
    let feat_tip = rev_list(&f.path, &["--max-count=1", "feat"]).remove(0);
    let root = rev_list(&f.path, &["--max-count=2"]).remove(1);
    git(
        &f.path,
        &["tag", "-a", "v1", "-m", "annotated v1", &feat_tip],
    );
    git(&f.path, &["tag", "lw", &root]);
    // 远程分支：建 bare remote 并 push。
    let remote = std::env::temp_dir().join(format!("bosk-remote-{}.git", std::process::id()));
    let _ = std::fs::remove_dir_all(&remote);
    std::fs::create_dir_all(&remote).expect("mkdir remote");
    git(&remote, &["init", "--bare", "-b", "main"]);
    let remote_str = remote.to_string_lossy().into_owned();
    git(&f.path, &["remote", "add", "origin", remote_str.as_str()]);
    git(&f.path, &["push", "-q", "origin", "main", "feat"]);

    let engine = f.engine();
    let head = engine.resolve_head().expect("resolve_head");
    assert_eq!(head.branch.as_deref(), Some("main"));
    assert!(!head.unborn && !head.detached);
    let head_commit = head.commit.expect("head commit");

    let refs = engine.list_refs().expect("list_refs");
    let find = |name: &str| {
        refs.iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("missing ref {name}: {refs:?}"))
    };
    let main = find("main");
    assert_eq!(main.kind, git_engine::RefKind::LocalBranch);
    assert!(main.is_head);
    assert!(main.peeled.is_none(), "分支 peeled 应为 None");
    let feat = find("feat");
    assert_eq!(feat.kind, git_engine::RefKind::LocalBranch);
    assert!(!feat.is_head);
    let origin_main = find("origin/main");
    assert_eq!(origin_main.kind, git_engine::RefKind::RemoteBranch);
    assert!(!origin_main.is_head, "远程分支不应标 is_head");
    let v1 = find("v1");
    assert_eq!(v1.kind, git_engine::RefKind::Tag);
    assert_ne!(
        v1.target,
        v1.peeled.expect("annotated tag 应有 peeled"),
        "annotated tag target 是 tag 对象"
    );
    assert_eq!(v1.peeled.expect("peeled").to_string(), feat_tip);
    let lw = find("lw");
    assert_eq!(lw.kind, git_engine::RefKind::Tag);
    assert!(lw.peeled.is_none(), "轻量 tag 无 peeled");
    assert_eq!(lw.target.to_string(), root);

    // 详情：HEAD（second commit）。
    let details = engine.commit_details(head_commit).expect("commit_details");
    assert_eq!(details.subject, "second commit");
    // body 保留除分隔空行外的全部字节（含末尾换行），与 git 语义一致。
    assert_eq!(details.body.as_deref(), Some("body line 1\nbody line 2\n"));
    assert_eq!(details.author.name, "Bosk Test");
    assert_eq!(details.author.email, "test@bosk.local");
    assert_eq!(details.author.time_unix, 1_700_000_120);
    assert_eq!(details.author.tz_offset_minutes, 0);
    assert_eq!(details.committer.time_unix, details.author.time_unix);
    assert_eq!(details.parents.len(), 1);
    // 树条目：f1.txt / f2.txt（Blob）。
    let names: Vec<&str> = details
        .tree_entries
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, ["f1.txt", "f2.txt"]);
    assert!(
        details
            .tree_entries
            .iter()
            .all(|e| e.kind == git_engine::EntryKind::Blob)
    );

    // 详情：root（无父）。
    let root_oid = Oid::from_hex(&root).expect("parse root oid");
    let root_details = engine.commit_details(root_oid).expect("root details");
    assert!(root_details.parents.is_empty());
    assert_eq!(root_details.subject, "root commit");

    // 不存在的 oid → ObjectMissing。
    let missing = Oid::from_hex("1111111111111111111111111111111111111111").expect("oid");
    let err = engine.commit_details(missing).expect_err("missing commit");
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
}

// ---------------------------------------------------------------------------
// tree / blob
// ---------------------------------------------------------------------------

#[test]
fn tree_blob_and_size_cap() {
    let f = Fixture::new("blob");
    std::fs::create_dir_all(f.path.join("a")).expect("mkdir");
    std::fs::write(f.path.join("a").join("nested.txt"), "nested content\n").expect("write");
    std::fs::write(f.path.join("text.txt"), "plain text\nline2\n").expect("write");
    let mut binary_bytes = vec![0x41u8; 64];
    binary_bytes[10] = 0; // NUL → 二进制
    std::fs::write(f.path.join("bin.dat"), &binary_bytes).expect("write");
    let big: Vec<u8> = vec![b'x'; 256 * 1024];
    std::fs::write(f.path.join("big.bin"), &big).expect("write big");
    git(&f.path, &["add", "."]);
    f.commit(1, "add files");

    let engine = f.engine();
    let head = engine.resolve_head().expect("head").commit.expect("commit");
    let details = engine.commit_details(head).expect("details");
    let entry = |name: &str| {
        details
            .tree_entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("missing entry {name}: {:?}", details.tree_entries))
            .oid
    };
    assert_eq!(details.tree_entries.len(), 5);
    assert_eq!(
        details
            .tree_entries
            .iter()
            .find(|e| e.name == "a")
            .map(|e| e.kind),
        Some(git_engine::EntryKind::Tree)
    );

    // list_tree 接受 commit oid 或 tree oid。
    let by_commit = engine.list_tree(head).expect("list_tree(commit)");
    let by_tree = engine.list_tree(details.tree).expect("list_tree(tree)");
    assert_eq!(by_commit, by_tree);

    // 文本 blob：roundtrip + text。
    let text_blob = engine
        .read_blob(entry("text.txt"), BlobOptions::default())
        .expect("read text blob");
    assert_eq!(text_blob.data, b"plain text\nline2\n");
    assert_eq!(text_blob.total_size, 17);
    assert!(!text_blob.truncated && !text_blob.binary);
    assert_eq!(text_blob.text.as_deref(), Some("plain text\nline2\n"));

    // 二进制 blob：binary + text=None。
    let bin_blob = engine
        .read_blob(entry("bin.dat"), BlobOptions::default())
        .expect("read bin blob");
    assert!(bin_blob.binary);
    assert_eq!(bin_blob.text, None);

    // 大小上限：超限不解压，只报 total_size。
    let capped = engine
        .read_blob(entry("big.bin"), BlobOptions { max_bytes: 1024 })
        .expect("read capped blob");
    assert!(capped.truncated);
    assert!(capped.data.is_empty());
    assert_eq!(capped.total_size, 256 * 1024);
    // max_bytes=0 → 只查大小。
    let probe = engine
        .read_blob(entry("text.txt"), BlobOptions { max_bytes: 0 })
        .expect("probe");
    assert!(probe.truncated && probe.data.is_empty() && probe.total_size == 17);

    // 按路径读取（嵌套）。
    let nested = engine
        .read_blob_by_path(head, "a/nested.txt", BlobOptions::default())
        .expect("read by path")
        .expect("nested blob present");
    assert_eq!(nested.text.as_deref(), Some("nested content\n"));
    // 目录/缺失 → None。
    assert_eq!(
        engine
            .read_blob_by_path(head, "a", BlobOptions::default())
            .expect("dir path"),
        None
    );
    assert_eq!(
        engine
            .read_blob_by_path(head, "no/such/file", BlobOptions::default())
            .expect("missing path"),
        None
    );
    // 非法路径 → PathInvalid。
    for bad in ["", "..", "a/../../x", "a\\b"] {
        let err = engine
            .read_blob_by_path(head, bad, BlobOptions::default())
            .expect_err("invalid path");
        assert_eq!(err.kind, EngineErrorKind::PathInvalid, "path {bad:?}");
    }
    // blob oid 传给 list_tree → InvalidInput。
    let err = engine
        .list_tree(entry("text.txt"))
        .expect_err("blob is not tree");
    assert_eq!(err.kind, EngineErrorKind::InvalidInput);
}

// ---------------------------------------------------------------------------
// generation cutoff
// ---------------------------------------------------------------------------

#[test]
fn generation_cutoff_prunes_with_commit_graph() {
    let f = Fixture::new("cutoff");
    for n in 1..=30 {
        f.commit(n, &format!("c{n}"));
    }
    git(&f.path, &["commit-graph", "write", "--reachable"]);
    let engine = f.engine();

    // 打开时快照应报告 graph 存在且 generation 可用。
    let cg = engine.repo_info().commit_graph.clone();
    match cg {
        CommitGraphInfo::Present {
            commit_count,
            generations_available,
            ..
        } => {
            assert_eq!(commit_count, 30);
            assert!(generations_available);
        }
        other => panic!("期望 Present，得到 {other:?}"),
    }
    assert_eq!(engine.max_generation().expect("max_generation"), Some(30));

    // min_generation = 21 → 恰好最新的 10 条，且每行 generation ≥ 21。
    let (rows, done) = read_all_with_done(
        &engine,
        CommitQuery {
            min_generation: Some(21),
            ..Default::default()
        },
    );
    assert_eq!(rows.len(), 10, "generation 截断应只剩最新 10 条");
    assert!(rows.iter().all(|r| r.generation.is_some_and(|g| g >= 21)));
    let git_newest10 = rev_list(&f.path, &["--max-count", "10"]);
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(
        engine_hashes, git_newest10,
        "截断窗口应与 rev-list --max-count 10 一致"
    );
    assert_eq!(done, Some((10, true)), "Done 应透出 cutoff_applied=true");

    // cutoff=1（根也算）→ 全量 30 条。
    let (all, _) = read_all_with_done(
        &engine,
        CommitQuery {
            min_generation: Some(1),
            ..Default::default()
        },
    );
    assert_eq!(all.len(), 30);
}

#[test]
fn generation_cutoff_falls_back_without_commit_graph() {
    let f = Fixture::new("cutoff-fallback");
    for n in 1..=30 {
        f.commit(n, &format!("c{n}"));
    }
    git(&f.path, &["commit-graph", "write", "--reachable"]);
    // 删图：文件或 commit-graphs 目录两种布局都处理。
    let info_dir = f.path.join(".git").join("objects").join("info");
    let _ = std::fs::remove_file(info_dir.join("commit-graph"));
    let _ = std::fs::remove_dir_all(info_dir.join("commit-graphs"));

    let engine = f.engine();
    assert_eq!(engine.repo_info().commit_graph, CommitGraphInfo::Absent);
    assert_eq!(engine.max_generation().expect("max_generation"), None);

    let (rows, done) = read_all_with_done(
        &engine,
        CommitQuery {
            min_generation: Some(21),
            ..Default::default()
        },
    );
    assert_eq!(
        rows.len(),
        30,
        "无图时 cutoff 退化为不截断（读全量，受 max_count 约束）"
    );
    assert_eq!(done, Some((30, false)), "Done 应透出 cutoff_applied=false");
    let git_all = rev_list(&f.path, &["--max-count", "30"]);
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(engine_hashes, git_all);
}

// ---------------------------------------------------------------------------
// since 时间截断
// ---------------------------------------------------------------------------

#[test]
fn since_cutoff_stops_walk_by_time() {
    let f = Fixture::new("since");
    for n in 1..=12 {
        f.commit(n, &format!("c{n}"));
    }
    // commit n 的时间 = base + n*60；since = base + 4*60 → 保留 4..=12 共 9 条。
    let engine = f.engine();
    let (rows, done) = read_all_with_done(
        &engine,
        CommitQuery {
            since: Some(1_700_000_000 + 4 * 60),
            ..Default::default()
        },
    );
    assert_eq!(rows.len(), 9, "since 应保留时间 >= cutoff 的提交");
    assert_eq!(done.map(|(t, _)| t), Some(9));
    let git_9 = rev_list(&f.path, &["--max-count", "9"]);
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(engine_hashes, git_9, "线性仓 since 窗口应等于最新 9 条");
    // 早于 cutoff 的提交时间检查。
    assert!(rows.iter().all(|r| r.commit_time >= 1_700_000_000 + 4 * 60));
}

// ---------------------------------------------------------------------------
// 取消语义
// ---------------------------------------------------------------------------

#[test]
fn explicit_cancel_stops_reader_thread() {
    const TOTAL: usize = 2000;
    let f = Fixture::new("cancel");
    f.seed_fast_history(TOTAL);
    let engine = f.engine();
    let stream = engine
        .stream_commits(CommitQuery {
            max_count: 10_000,
            chunk_size: 1,
            ..Default::default()
        })
        .expect("stream");
    // 立即取消：生产端不可能在取消前跑完 2000 条历史，取消后读取线程
    // 必须在下一个提交边界停止（避免快机器上的时序竞争）。
    stream.cancel();
    let mut rows_total = 0usize;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let outcome = git_engine::drain_available(&stream, |event| match event {
            DrainEvent::Batch { start_index, rows } => {
                assert_eq!(start_index, rows_total, "批次必须连续");
                rows_total += rows.len();
            }
            DrainEvent::Done { .. } => {}
        });
        match outcome {
            DrainOutcome::Finished => break,
            DrainOutcome::Failed(msg) => {
                assert!(
                    msg.contains("Cancelled"),
                    "取消后应以 Cancelled 收尾，得到：{msg}"
                );
                break;
            }
            DrainOutcome::Pending => {
                assert!(Instant::now() < deadline, "timeout");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    assert!(
        stream.wait_stopped(Duration::from_secs(10)),
        "cancel 后读取线程应在超时前退出"
    );
    assert!(
        rows_total < TOTAL,
        "取消时不应已读完全部（got {rows_total}/{TOTAL}）"
    );
}

#[test]
fn dropping_receiver_stops_reader_thread() {
    let f = Fixture::new("drop-rx");
    for n in 1..=60 {
        f.commit_empty(n, &format!("c{n}"));
    }
    let engine = f.engine();
    let stream = engine
        .stream_commits(CommitQuery {
            chunk_size: 1,
            ..Default::default()
        })
        .expect("stream");
    let stopped = stream.stopped_flag();
    // 读到首批后丢弃接收端（断开路径）。
    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let outcome = git_engine::drain_available(&stream, |event| match event {
            DrainEvent::Batch { rows, .. } => got += rows.len(),
            DrainEvent::Done { .. } => {}
        });
        match outcome {
            DrainOutcome::Finished => break,
            DrainOutcome::Failed(msg) => panic!("failed: {msg}"),
            DrainOutcome::Pending => {
                if got > 0 || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    drop(stream);
    let started = Instant::now();
    while !stopped.load(std::sync::atomic::Ordering::Acquire) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "接收端断开后线程应停止"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// sha256 仓库拒绝
// ---------------------------------------------------------------------------

#[test]
fn sha256_repo_is_rejected_as_unsupported() {
    let path = std::env::temp_dir().join(format!("bosk-sha256-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("mkdir");
    let out = Command::new("git")
        .args(["init", "-b", "main", "--object-format=sha256"])
        .current_dir(&path)
        .output()
        .expect("spawn git init sha256");
    if !out.status.success() {
        // 老 git 不支持 sha256：跳过（不硬性失败）。
        eprintln!("skip sha256 test: {}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(&path);
        return;
    }
    let err = open(&path).expect_err("sha256 should be rejected");
    // 两种拒绝路径都算达标：gix 未启用 sha256 feature 时 discover 即失败
    // （RepoOpen）；若上游能 discover，open 内的 object_hash 检查兜底
    //（Unsupported）。
    assert!(
        matches!(
            err.kind,
            EngineErrorKind::RepoOpen | EngineErrorKind::Unsupported
        ),
        "sha256 仓库应被拒绝，实际: {err}"
    );
    let _ = std::fs::remove_dir_all(&path);
}
