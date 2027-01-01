//! git-engine 对照系统 git CLI 的验收测试（issue #10：与 `git rev-list`
//! 结果校验）。
//!
//! 用 git CLI 在临时目录构造确定性夹具（提交时间严格递增），引擎读出的
//! 序列须与 `git rev-list` 的 count / 哈希集合 / date-order 逐位一致，且满
//! 足「子先父后」；线性仓上再与 `--topo-order` 逐位一致。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use git_engine::{CommitQuery, CommitRow, CommitStream, DrainEvent, DrainOutcome, GitEngine, open};

struct Fixture {
    path: PathBuf,
}

impl Fixture {
    /// 建一个空 git 仓库，本地身份 + 确定性递增时间。
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("bosk-git-engine-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        Fixture { path }
    }

    /// 一次确定性提交：序号 `n` 决定时间与文件名，保证时间单调递增。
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
        let commit = self
            .raw(&[
                ("GIT_AUTHOR_DATE", date.as_str()),
                ("GIT_COMMITTER_DATE", date.as_str()),
            ])
            .args(["commit", "-m", message])
            .output()
            .expect("git commit");
        assert!(
            commit.status.success(),
            "git commit {message} failed: {}",
            String::from_utf8_lossy(&commit.stderr)
        );
    }

    /// 不改文件的确定性空提交（快）：取消测试用。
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

    /// 从 `base`（提交号）分出分支并提交 `k` 次。
    fn branch_and_commit(&self, branch: &str, base: usize, k: usize) {
        git(&self.path, &["checkout", "-q", "-b", branch]);
        for i in 0..k {
            self.commit(base + i, &format!("{branch} commit {i}"));
        }
        git(&self.path, &["checkout", "-q", "main"]);
    }

    /// `git checkout main` 后把 branch merge 回 main。
    fn merge(&self, branch: &str, n: usize) {
        let ts = 1_700_000_000i64 + n as i64 * 60;
        let date = format!("{ts} +0000");
        let msg = format!("merge {branch}");
        let out = self
            .raw(&[
                ("GIT_AUTHOR_DATE", date.as_str()),
                ("GIT_COMMITTER_DATE", date.as_str()),
            ])
            .args(["merge", "--no-ff", "-m", msg.as_str(), branch])
            .output()
            .expect("git merge");
        assert!(
            out.status.success(),
            "git merge {branch} failed (status={:?})\nstdout: {}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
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

/// 同步消费引擎流到 Done，返回全部行与 Done 信息 (total, cutoff_applied)。
fn read_all_with_done(
    engine: &dyn GitEngine,
    query: CommitQuery,
) -> (Vec<CommitRow>, Option<(usize, bool)>) {
    let stream: CommitStream = engine
        .stream_commits(query)
        .expect("stream_commits should succeed");
    let mut rows: Vec<CommitRow> = Vec::new();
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
            } => {
                done = Some((total, cutoff_applied));
            }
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

fn read_all(engine: &dyn GitEngine, query: CommitQuery) -> Vec<CommitRow> {
    read_all_with_done(engine, query).0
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

/// 「子先父后」性质：任意提交出现前，其全部子提交（在窗口内）已出现。
fn assert_children_before_parents(rows: &[CommitRow]) {
    let position: HashMap<String, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.oid.to_string(), i))
        .collect();
    for (i, row) in rows.iter().enumerate() {
        for p in &row.parents {
            if let Some(&pi) = position.get(&p.to_string()) {
                assert!(
                    i < pi,
                    "父提交 {} 出现在其子提交 {} 之前（topo 序被破坏）",
                    p,
                    row.oid
                );
            }
        }
    }
}

#[test]
fn linear_history_matches_git_topo_and_date_order() {
    let f = Fixture::new("linear");
    for n in 1..=12 {
        f.commit(n, &format!("linear commit {n}"));
    }
    let engine = open(&f.path).expect("open");
    let rows = read_all(&engine, CommitQuery::default());
    assert_eq!(rows.len(), 12, "引擎读出条数应等于仓库提交数");

    // count：`git rev-list --count --max-count=10000 HEAD`。
    let count = rev_list(&f.path, &["--count", "--max-count", "10000"]);
    assert_eq!(count, ["12"], "git 侧条数");
    // 前几条 hash 顺序对照（线性仓三种序全同）。
    let git_default = rev_list(&f.path, &[]);
    let git_topo = rev_list(&f.path, &["--topo-order"]);
    let git_date = rev_list(&f.path, &["--date-order"]);
    assert_eq!(git_default, git_topo, "线性仓默认序 == topo 序");
    assert_eq!(git_default, git_date, "线性仓默认序 == date 序");
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(engine_hashes.first(), git_default.first(), "首条应为 HEAD");
    assert_eq!(
        engine_hashes, git_default,
        "线性仓引擎序应与 git rev-list 逐位一致"
    );
    assert_children_before_parents(&rows);

    // 元数据抽查：首条 subject / author。
    assert!(rows[0].subject.contains("linear commit 12"));
    assert_eq!(rows[0].author, "Bosk Test");
    assert!(
        rows.last().map(|r| r.parents.is_empty()).unwrap_or(false),
        "根提交无父"
    );
    // 装饰：main 在 HEAD 行，且标记 is_head。
    let head_refs = &rows[0].refs;
    assert!(
        head_refs.iter().any(|d| d.name == "main" && d.is_head),
        "HEAD 行应有 main 装饰: {head_refs:?}"
    );
}

#[test]
fn branch_merge_topology_matches_git_cli() {
    let f = Fixture::new("merge");
    for n in 1..=6 {
        f.commit(n, &format!("main {n}"));
    }
    f.branch_and_commit("feat", 100, 3);
    f.commit(7, "main 7");
    f.merge("feat", 200);
    f.commit(8, "main 8 after merge");

    let engine = open(&f.path).expect("open");
    let rows = read_all(&engine, CommitQuery::default());
    let count_line = rev_list(&f.path, &["--count"]);
    let total: usize = count_line
        .first()
        .and_then(|l| l.parse().ok())
        .expect("git rev-list --count yields a number");
    assert_eq!(rows.len(), total, "条数应与 git 全量一致");

    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    let git_hashes = rev_list(&f.path, &[]);
    let mut a = engine_hashes.clone();
    a.sort();
    let mut b = git_hashes.clone();
    b.sort();
    assert_eq!(a, b, "哈希集合应完全一致");

    let git_date = rev_list(&f.path, &["--date-order"]);
    assert_eq!(
        engine_hashes, git_date,
        "单调时间仓引擎序（date-order 语义）应与 git --date-order 一致"
    );
    assert_children_before_parents(&rows);

    // merge 提交应有 2 个父提交。
    let merge_row = rows
        .iter()
        .find(|r| r.subject.contains("merge feat"))
        .expect("find merge commit");
    assert_eq!(merge_row.parents.len(), 2, "merge 提交应有两个父");

    // 装饰：feat 分支应落在它的 tip 行上。
    let feat_tip = rev_list(&f.path, &["--max-count=1", "feat"]).remove(0);
    let feat_row = rows
        .iter()
        .find(|r| r.oid.to_string() == feat_tip)
        .expect("feat tip in engine window");
    assert!(
        feat_row.refs.iter().any(|d| d.name == "feat"),
        "feat tip 行应有 feat 装饰: {:?}",
        feat_row.refs
    );

    // verify 模块在夹具仓上全绿（trait 方法入口）。
    let report = engine.verify_against_git_cli(&rows, rows.len());
    assert!(
        report.all_ok(),
        "verify report 应全绿: {:?}",
        git_engine::verify::summarize(&report)
    );
}

#[test]
fn max_count_truncates_stream() {
    let f = Fixture::new("truncate");
    for n in 1..=30 {
        f.commit(n, &format!("c{n}"));
    }
    let engine = open(&f.path).expect("open");
    let (rows, done) = read_all_with_done(
        &engine,
        CommitQuery {
            max_count: 10,
            chunk_size: 4,
            ..Default::default()
        },
    );
    assert_eq!(rows.len(), 10, "max_count 应截断流");
    assert_eq!(done.map(|(total, _)| total), Some(10), "Done.total 应为 10");
    let git_head10 = rev_list(&f.path, &["--max-count", "10"]);
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(engine_hashes, git_head10, "截断窗口内顺序与 git 一致");
}

/// 空提交（不改文件的机器人/CI 提交）也是行：数量、顺序、元数据与 git
/// rev-list 逐位一致，topo 性质（子先父后）保持（commit_empty 的真实用例）。
#[test]
fn empty_commits_stream_and_match_git() {
    let f = Fixture::new("empty");
    f.commit(1, "real 1");
    for n in 1..=5 {
        f.commit_empty(10 + n, &format!("empty {n}"));
    }
    f.commit(2, "real 2");

    let engine = open(&f.path).expect("open");
    let rows = read_all(&engine, CommitQuery::default());
    assert_eq!(rows.len(), 7, "空提交也占一行");
    assert_eq!(rows[0].subject, "real 2");
    assert_eq!(rows[1].subject, "empty 5");
    assert_eq!(rows[6].subject, "real 1");

    let git_hashes = rev_list(&f.path, &[]);
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    assert_eq!(engine_hashes, git_hashes, "含空提交的线性仓序应与 git 一致");
    assert_children_before_parents(&rows);
    assert!(
        rows.last().map(|r| r.parents.is_empty()).unwrap_or(false),
        "根提交无父"
    );
}
