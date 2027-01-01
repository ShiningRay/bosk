//! 与 `GitEngine::stream_commits` 的真实集成测试（issue #15 验收）：
//! 真实临时 git 仓库（`git fast-import` 构造，确定性递增时间戳）→ gix 读引擎
//! 流式推进提交 → CommitListModel 批量应用 → 限频 notify；
//! 并输出 10k 提交灌入的实测数字（耗时、notify 次数）。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use git_engine::CommitQuery;
use viewmodels::{ChangeNotice, CommitListSnapshot, RepoSession};

/// 临时 git 仓库夹具（drop 时删除目录）。
struct Fixture {
    path: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("bosk-viewmodels-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture dir");
        for args in [
            ["init", "-b", "main"].as_slice(),
            ["config", "user.email", "test@bosk.local"].as_slice(),
            ["config", "user.name", "Bosk Test"].as_slice(),
        ] {
            git(&path, args);
        }
        Self { path }
    }

    /// 用 `git fast-import` 构造 `count` 个提交的线性链（提交 i 的时间戳
    /// 严格递增 → walk 顺序确定：第 i 条 subject == "commit {i}"）。
    fn fast_import(&self, count: usize) {
        let mut child = Command::new("git")
            .args(["fast-import"])
            .current_dir(&self.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn git fast-import");
        let stdin = child.stdin.take().expect("fast-import stdin");
        let mut writer = std::io::BufWriter::new(stdin);
        for i in 1..=count {
            let ts = 1_700_000_000i64 + i as i64 * 60;
            let message = format!("commit {i}\n");
            let content = format!("content {i}\n");
            write!(writer, "commit refs/heads/main\nmark :{i}\n").expect("write commit line");
            writeln!(writer, "author Bosk Test <test@bosk.local> {ts} +0000")
                .expect("write author");
            write!(
                writer,
                "committer Bosk Test <test@bosk.local> {ts} +0000\ndata {}\n{message}",
                message.len()
            )
            .expect("write committer+message");
            write!(
                writer,
                "M 100644 inline f.txt\ndata {}\n{content}",
                content.len()
            )
            .expect("write fileentry");
        }
        writer.flush().expect("flush fast-import stream");
        drop(writer); // 关闭 stdin：fast-import 收尾
        let status = child.wait().expect("wait fast-import");
        assert!(status.success(), "git fast-import failed");
    }

    fn rev_list(&self) -> Vec<String> {
        let out = Command::new("git")
            .args(["rev-list", "HEAD"])
            .current_dir(&self.path)
            .output()
            .expect("spawn git rev-list");
        assert!(out.status.success(), "rev-list failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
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

fn wait_until_complete(session: &RepoSession<()>, timeout: Duration) -> CommitListSnapshot {
    let start = Instant::now();
    loop {
        let snap = session.commit_snapshot();
        if !snap.is_loading() {
            return snap;
        }
        assert!(
            start.elapsed() < timeout,
            "流未在 {timeout:?} 内完结：total_seen={} status={:?}",
            snap.total_seen(),
            snap.status()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn count_subscriber() -> (Arc<AtomicU64>, Arc<AtomicU64>, Arc<Mutex<Vec<u64>>>) {
    (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(Mutex::new(Vec::new())),
    )
}

#[test]
fn stream_commits_feeds_commit_list_model_end_to_end() {
    let fixture = Fixture::new("e2e");
    fixture.fast_import(200);
    let session = RepoSession::open_repo(&fixture.path).expect("open repo session");
    let (hits, events_sum, revisions) = count_subscriber();
    let _subscription;
    {
        let (hits, events_sum, revisions) = (
            Arc::clone(&hits),
            Arc::clone(&events_sum),
            Arc::clone(&revisions),
        );
        // 订阅句柄必须持有：drop 即退订。
        _subscription = session.subscribe(move |notice: &ChangeNotice| {
            hits.fetch_add(1, Ordering::Relaxed);
            events_sum.fetch_add(notice.events, Ordering::Relaxed);
            revisions
                .lock()
                .expect("revisions lock")
                .push(notice.revision);
        });
    }

    let t0 = Instant::now();
    session
        .start_commit_stream(CommitQuery {
            max_count: 200,
            chunk_size: 50,
            ..CommitQuery::default()
        })
        .expect("start commit stream");
    let snapshot = wait_until_complete(&session, Duration::from_secs(30));
    let elapsed = t0.elapsed();
    // 让最后一批限频通知送达。
    std::thread::sleep(Duration::from_millis(200));

    // 与 git CLI 对账：顺序、oid、subject 全量一致（线性链顺序唯一确定）。
    let expected = fixture.rev_list();
    assert_eq!(expected.len(), 200);
    assert_eq!(snapshot.len(), 200, "窗口应包含全部 200 条");
    assert_eq!(snapshot.window_start(), 0);
    assert_eq!(snapshot.total_seen(), 200);
    for (i, row) in snapshot.rows().iter().enumerate() {
        assert_eq!(
            row.oid.to_string(),
            expected[i],
            "第 {i} 行 oid 与 rev-list 一致"
        );
        assert_eq!(
            row.subject,
            format!("commit {}", 200 - i),
            "顺序确定（新→旧）"
        );
    }
    assert!(snapshot.is_complete());
    assert!(
        snapshot.revision() == session.revision(),
        "模型与会话 revision 一致"
    );
    assert!(hits.load(Ordering::Relaxed) >= 1, "至少一次限频通知");
    assert!(
        events_sum.load(Ordering::Relaxed) >= 5,
        "reset + 4 批 + complete 全部合并交付"
    );
    let delivered = revisions.lock().expect("revisions lock").last().copied();
    assert_eq!(
        delivered,
        Some(session.revision()),
        "最终通知携带最新 revision"
    );
    println!(
        "[viewmodels e2e] 200 commits: {elapsed:?}, {} notify 次（{} 事件合并）",
        hits.load(Ordering::Relaxed),
        events_sum.load(Ordering::Relaxed)
    );
}

#[test]
fn ingest_10k_commits_reports_real_numbers() {
    let fixture = Fixture::new("perf-10k");
    let t_gen = Instant::now();
    fixture.fast_import(10_000);
    let gen_elapsed = t_gen.elapsed();

    let session = RepoSession::open_repo(&fixture.path).expect("open repo session");
    let (hits, _events, _revisions) = count_subscriber();
    let _subscription;
    {
        let hits = Arc::clone(&hits);
        _subscription = session.subscribe(move |_notice: &ChangeNotice| {
            hits.fetch_add(1, Ordering::Relaxed);
        });
    }

    let t0 = Instant::now();
    session
        .start_commit_stream(CommitQuery {
            max_count: 10_000,
            chunk_size: 500,
            ..CommitQuery::default()
        })
        .expect("start commit stream");
    let snapshot = wait_until_complete(&session, Duration::from_secs(120));
    let ingest_elapsed = t0.elapsed();
    std::thread::sleep(Duration::from_millis(200));

    let notifies = hits.load(Ordering::Relaxed);
    assert_eq!(snapshot.total_seen(), 10_000);
    assert_eq!(snapshot.len(), 10_000, "默认窗口 100_000 不裁剪 10k");
    assert!(snapshot.is_complete());
    assert_eq!(snapshot.row(0).expect("row 0").subject, "commit 10000");
    assert_eq!(snapshot.row(9999).expect("row 9999").subject, "commit 1");
    // 限频上界：17ms 窗口。
    let window_ms = session.notify_window().as_millis() as u64;
    assert!(
        notifies * window_ms <= ingest_elapsed.as_millis() as u64 + 2 * window_ms,
        "notify 限频违约：{ingest_elapsed:?} 内 {notifies} 次"
    );
    assert!(notifies >= 1);
    println!("[viewmodels perf] fast-import 10k commits 生成：{gen_elapsed:?}");
    println!(
        "[viewmodels perf] 10k 提交流式灌入模型：{ingest_elapsed:?}（{:.0} rows/s），\
         model revision={}，notify 合并交付 {notifies} 次（推送 {} 个 revision 事件）",
        10_000.0 / ingest_elapsed.as_secs_f64(),
        snapshot.revision(),
        session.revision()
    );
}

#[test]
#[ignore = "需要本机夹具 C:\\Users\\ShiningRay\\bench-fixtures\\repo-1m（100 万提交）"]
fn repo_1m_fixture_stream_first_10k() {
    let path = std::env::var_os("BOSK_REPO_1M")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\ShiningRay\bench-fixtures\repo-1m"));
    assert!(path.exists(), "夹具不存在：{}", path.display());
    let session = RepoSession::open_repo(&path).expect("open repo-1m");
    let (hits, _events, _revisions) = count_subscriber();
    let _subscription;
    {
        let hits = Arc::clone(&hits);
        _subscription = session.subscribe(move |_notice: &ChangeNotice| {
            hits.fetch_add(1, Ordering::Relaxed);
        });
    }
    let t0 = Instant::now();
    session
        .start_commit_stream(CommitQuery {
            max_count: 10_000,
            chunk_size: 500,
            ..CommitQuery::default()
        })
        .expect("start commit stream");
    let snapshot = wait_until_complete(&session, Duration::from_secs(120));
    let elapsed = t0.elapsed();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(snapshot.total_seen(), 10_000);
    assert!(snapshot.is_complete());
    // 提交时间新→旧（时间相同也保持不升）。
    for pair in snapshot.rows().windows(2) {
        assert!(
            pair[0].commit_time >= pair[1].commit_time,
            "顺序应为提交时间新→旧"
        );
    }
    println!(
        "[viewmodels perf] repo-1m（100 万提交仓库）流式取前 10k：{elapsed:?}（{:.0} rows/s），\
         notify 合并交付 {} 次",
        10_000.0 / elapsed.as_secs_f64(),
        hits.load(Ordering::Relaxed)
    );
}
