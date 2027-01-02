//! GitHub 通知 / My Work / rerun checks / 分支清理 / commit `#123` 链接集成测试
//! （issue #68 验收）：
//! - fake `PrApi` + 真实 git 临时仓库：通知轮询检测/去重/已读/限频、rerun 计划
//!   与请求记录、squash/rebase merge 分支匹配与本地分支删除（真实 git）；
//! - GPUI：PR 面板 rerun 确认对话框、分支清理视图与显式确认删除、Workbench
//!   通知中心徽标/列表/点击跳转（切仓库标签 + 选中 PR）、My Work 收件箱
//!   筛选/打开/未打开仓库提示、Commit Graph `#123` 链接（仅 GitHub remote）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use github::{
    BranchRef, CheckRun, CheckState, CheckStatus, GitHubError, GitHubHost, Label, MyWorkCategory,
    MyWorkFilter, MyWorkItem, NotificationKind, PrFilter, PrWatchState, PullRequest,
    PullRequestDetail, PullRequestFiles, RepositoryRef, RerunMode, RerunRequest, ReviewSignal,
    ReviewVerdict, User,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, SharedString, TestAppContext};
use ui_workbench::commit_graph::{CommitGraphSession, issue_base_from_phase};
use ui_workbench::github_pr::{
    GitHubRemote, PrActionKind, PrApi, PrHub, PrHubFactory, PrHubFactoryOverride, PrOptions,
    PrPhase,
};
use ui_workbench::my_work::{MyWorkApi, MyWorkHub, MyWorkOptions, MyWorkPhase};
use ui_workbench::panels::{CommitListPanel, PullRequestPanel};
use ui_workbench::pr_panel::{PrDialogKind, PrViewMode};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WorkbenchView, register_workbench_panels,
};

// ---------------------------------------------------------------------------
// 真实 git 仓库夹具
// ---------------------------------------------------------------------------

struct TestRepo {
    path: PathBuf,
}

impl TestRepo {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-github-notify-it-{name}-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            std::thread::current().name().unwrap_or("t").len()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        git(&path, &["init", "-q", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        git(&path, &["config", "core.autocrlf", "false"]);
        std::fs::write(path.join("README.md"), "# test\n").expect("write readme");
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "base commit"]);
        Self { path }
    }

    fn create_branch(&self, branch: &str, file: &str, content: &str) {
        git(&self.path, &["checkout", "-q", "-b", branch, "main"]);
        std::fs::write(self.path.join(file), content).expect("write branch file");
        git(&self.path, &["add", "."]);
        git(
            &self.path,
            &["commit", "-q", "-m", &format!("commit on {branch}")],
        );
        git(&self.path, &["checkout", "-q", "main"]);
    }

    fn commit_on_main(&self, message: &str) {
        let file = format!("note-{}.txt", message.len());
        std::fs::write(self.path.join(file), message).expect("write note");
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-q", "-m", message]);
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
    }

    fn branch_exists(&self, branch: &str) -> bool {
        let out = Command::new("git")
            .args(["branch", "--list", branch])
            .current_dir(&self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git branch --list");
        !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
        register_workbench_panels(cx);
    });
}

// ---------------------------------------------------------------------------
// 模型夹具
// ---------------------------------------------------------------------------

fn repo_ref(full_name: &str, fork: bool) -> RepositoryRef {
    let (owner, name) = full_name.split_once('/').unwrap();
    RepositoryRef {
        id: None,
        name: name.to_string(),
        full_name: full_name.to_string(),
        owner: Some(User {
            login: owner.to_string(),
            ..User::default()
        }),
        html_url: Some(format!("https://github.com/{full_name}")),
        clone_url: None,
        ssh_url: None,
        fork,
    }
}

fn make_pr(
    number: u64,
    title: &str,
    state: &str,
    merged: bool,
    head: &str,
    head_repo: &str,
) -> PullRequest {
    PullRequest {
        number,
        title: title.to_string(),
        state: state.to_string(),
        draft: false,
        merged,
        merged_at: if merged {
            Some("2027-01-01T00:00:00Z".to_string())
        } else {
            None
        },
        user: Some(User {
            login: "alice".to_string(),
            ..User::default()
        }),
        head: Some(BranchRef {
            ref_name: head.to_string(),
            sha: format!("head{number}"),
            label: Some(format!("alice:{head}")),
            repo: Some(repo_ref(head_repo, false)),
        }),
        base: Some(BranchRef {
            ref_name: "main".to_string(),
            sha: "basesha".to_string(),
            label: Some("ShiningRay:main".to_string()),
            repo: Some(repo_ref("ShiningRay/bosk", false)),
        }),
        html_url: format!("https://github.com/ShiningRay/bosk/pull/{number}"),
        body: Some("body".to_string()),
        created_at: None,
        updated_at: Some("2027-01-02T00:00:00Z".to_string()),
        labels: Vec::<Label>::new(),
        comments: 0,
        review_comments: 0,
    }
}

fn make_detail(pr: PullRequest) -> PullRequestDetail {
    PullRequestDetail {
        pull: pr,
        additions: Some(10),
        deletions: Some(2),
        changed_files: Some(1),
        mergeable: Some(true),
        mergeable_state: Some("clean".into()),
        requested_reviewers: vec![User {
            login: "me".into(),
            ..User::default()
        }],
        assignees: vec![],
        milestone: None,
    }
}

fn rerun_check_runs() -> Vec<CheckRun> {
    vec![
        CheckRun {
            id: Some(10),
            name: "build".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            details_url: Some("https://github.com/ShiningRay/bosk/actions/runs/500/job/1".into()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(11),
            name: "test-a".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details_url: Some("https://github.com/ShiningRay/bosk/actions/runs/500/job/2".into()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(21),
            name: "lint-app".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            details_url: None,
            html_url: None,
            started_at: None,
            completed_at: None,
        },
    ]
}

// ---------------------------------------------------------------------------
// Fake PrApi（通知快照 / rerun 请求记录 / PR 数据）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeData {
    open: Vec<PullRequest>,
    draft: Vec<PullRequest>,
    merged: Vec<PullRequest>,
    closed: Vec<PullRequest>,
    branch_prs: HashMap<String, Vec<PullRequest>>,
    details: HashMap<u64, PullRequestDetail>,
    checks: HashMap<String, CheckStatus>,
    files: HashMap<u64, PullRequestFiles>,
    watch_states: Vec<PrWatchState>,
    watch_error: Option<GitHubError>,
    rerun_error: Option<GitHubError>,
}

struct FakeNotifyApi {
    data: Mutex<FakeData>,
    calls: Mutex<Vec<String>>,
    rerun_requests: Mutex<Vec<Vec<RerunRequest>>>,
}

impl FakeNotifyApi {
    fn new(data: FakeData) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(data),
            calls: Mutex::new(Vec::new()),
            rerun_requests: Mutex::new(Vec::new()),
        })
    }

    fn record(&self, call: impl Into<String>) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(call.into());
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn request_batches(&self) -> Vec<Vec<RerunRequest>> {
        self.rerun_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl PrApi for FakeNotifyApi {
    fn list_pull_requests(&self, filter: PrFilter) -> Result<Vec<PullRequest>, GitHubError> {
        self.record(format!("list:{}", filter.as_str()));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(match filter {
            PrFilter::Open => data.open.clone(),
            PrFilter::Draft => data.draft.clone(),
            PrFilter::Merged => data.merged.clone(),
            PrFilter::Closed => data.closed.clone(),
        })
    }

    fn pull_requests_for_branch(&self, branch: &str) -> Result<Vec<PullRequest>, GitHubError> {
        self.record(format!("branch:{branch}"));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(data.branch_prs.get(branch).cloned().unwrap_or_default())
    }

    fn pull_request_detail(&self, number: u64) -> Result<PullRequestDetail, GitHubError> {
        self.record(format!("detail:{number}"));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        data.details
            .get(&number)
            .cloned()
            .ok_or_else(|| GitHubError::Http {
                status: 404,
                message: format!("PR #{number} not found"),
            })
    }

    fn pull_request_checks(&self, head_sha: &str) -> Result<CheckStatus, GitHubError> {
        self.record(format!("checks:{head_sha}"));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(data
            .checks
            .get(head_sha)
            .cloned()
            .unwrap_or_else(|| CheckStatus::from_check_runs(Vec::new())))
    }

    fn pull_request_files(&self, number: u64) -> Result<PullRequestFiles, GitHubError> {
        self.record(format!("files:{number}"));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(data.files.get(&number).cloned().unwrap_or_default())
    }

    fn watched_pr_states(&self) -> Result<Vec<PrWatchState>, GitHubError> {
        self.record("watched");
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(err) = &data.watch_error {
            return Err(err.clone());
        }
        Ok(data.watch_states.clone())
    }

    fn rerun_requests(&self, requests: &[RerunRequest]) -> Result<usize, GitHubError> {
        self.record(format!("rerun:{}", requests.len()));
        self.rerun_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(requests.to_vec());
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(err) = &data.rerun_error {
            return Err(err.clone());
        }
        Ok(requests.len())
    }
}

fn watch_state(number: u64, title: &str, branch: &str) -> PrWatchState {
    PrWatchState {
        number,
        title: title.to_string(),
        html_url: format!("https://github.com/ShiningRay/bosk/pull/{number}"),
        state: "open".to_string(),
        draft: false,
        merged: false,
        author: Some("alice".to_string()),
        head_ref: Some(branch.to_string()),
        head_sha: Some(format!("head{number}")),
        requested_reviewers: vec!["me".to_string()],
        reviews: vec![
            ReviewSignal {
                reviewer: "bob".to_string(),
                verdict: ReviewVerdict::Approved,
            },
            ReviewSignal {
                reviewer: "carol".to_string(),
                verdict: ReviewVerdict::ChangesRequested,
            },
        ],
        checks_state: Some(CheckState::Failure),
        updated_at: Some("2027-01-02T03:04:05Z".to_string()),
    }
}

fn make_hub(
    repo: &TestRepo,
    api: Arc<FakeNotifyApi>,
    full_name: &str,
    options: PrOptions,
) -> (Arc<PrHub>, Arc<CommitGraphSession>) {
    let session = repo.session();
    let (owner, name) = full_name.split_once('/').unwrap();
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        api as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: owner.to_string(),
            repo: name.to_string(),
        },
        vec![full_name.to_string()],
        "origin",
        options,
    );
    hub.update_account("github.com".to_string(), "me".to_string());
    (hub, session)
}

fn test_options() -> PrOptions {
    PrOptions {
        auto_refresh: Duration::ZERO,
        notification_poll: Duration::from_millis(120),
        ..PrOptions::default()
    }
}

fn wait_hub_ready(hub: &Arc<PrHub>) {
    wait_until("hub initial load settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        matches!(snap.phase, PrPhase::Ready { .. })
            && !snap.initializing
            && !snap.list_loading
            && !snap.branch_loading
    });
}

// ---------------------------------------------------------------------------
// PrHub：通知轮询检测 / 去重 / 已读 / 限频
// ---------------------------------------------------------------------------

#[test]
fn hub_notifications_detect_dedupe_read_and_rate_limit() {
    let repo = TestRepo::new("notify-hub");
    let fake = FakeNotifyApi::new(FakeData {
        watch_states: vec![watch_state(7, "Add notifications", "feature/notify")],
        ..FakeData::default()
    });
    let (hub, _session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);

    // 首次自动轮询到期 → 四类高信号通知。
    assert!(hub.maybe_poll_notifications());
    wait_until("notifications polled", Duration::from_secs(10), || {
        !hub.snapshot().notifications_loading && !hub.snapshot().notifications.is_empty()
    });
    let snap = hub.snapshot();
    let kinds: Vec<NotificationKind> = snap.notifications.iter().map(|event| event.kind).collect();
    assert!(
        kinds.contains(&NotificationKind::ReviewRequested),
        "{kinds:?}"
    );
    assert!(kinds.contains(&NotificationKind::Approved), "{kinds:?}");
    assert!(
        kinds.contains(&NotificationKind::ChangesRequested),
        "{kinds:?}"
    );
    assert!(kinds.contains(&NotificationKind::ChecksFailed), "{kinds:?}");
    assert_eq!(snap.notifications.len(), 4);
    assert_eq!(snap.unread_notifications(), 4);
    assert!(snap.notifications.iter().all(|event| !event.read));
    assert!(snap.notifications[0].repo == "ShiningRay/bosk");
    assert_eq!(
        snap.notifications[0].branch.as_deref(),
        Some("feature/notify")
    );

    // 限频：距上次轮询不足 120ms → 不触发。
    let calls_before = fake.calls().len();
    assert!(!hub.maybe_poll_notifications(), "must be rate limited");
    assert_eq!(fake.calls().len(), calls_before);

    // 到期后再轮询：相同快照不重复产生通知（不刷屏）。
    std::thread::sleep(Duration::from_millis(140));
    assert!(hub.maybe_poll_notifications());
    wait_until("second poll settles", Duration::from_secs(10), || {
        !hub.snapshot().notifications_loading
    });
    assert_eq!(hub.snapshot().notifications.len(), 4);
    assert!(fake.calls().iter().any(|call| call == "watched"));

    // 标记单条已读 / 全部已读 / 清空（重置检测器基线）。
    let id = hub.snapshot().notifications[0].id.clone();
    assert!(hub.mark_notification_read(&id));
    assert!(
        !hub.mark_notification_read(&id),
        "already read is idempotent"
    );
    assert_eq!(hub.snapshot().unread_notifications(), 3);
    assert!(hub.mark_all_notifications_read());
    assert_eq!(hub.snapshot().unread_notifications(), 0);
    assert!(hub.clear_notifications());
    assert!(hub.snapshot().notifications.is_empty());

    // 清空后手动立即轮询（不受限频）：重新提示当前高信号状态。
    assert!(hub.poll_notifications());
    wait_until("repoll after clear", Duration::from_secs(10), || {
        !hub.snapshot().notifications_loading && !hub.snapshot().notifications.is_empty()
    });
    assert_eq!(hub.snapshot().notifications.len(), 4);
}

#[test]
fn hub_notifications_error_is_reported_and_recovers() {
    let repo = TestRepo::new("notify-error");
    let fake = FakeNotifyApi::new(FakeData {
        watch_error: Some(GitHubError::Http {
            status: 403,
            message: "Resource not accessible".into(),
        }),
        ..FakeData::default()
    });
    let (hub, _session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);
    assert!(hub.poll_notifications());
    wait_until("watch error settled", Duration::from_secs(10), || {
        !hub.snapshot().notifications_loading
    });
    let snap = hub.snapshot();
    assert!(
        snap.notifications_error.is_some(),
        "{:?}",
        snap.notifications_error
    );
    assert!(snap.notifications.is_empty());

    // 恢复：清空错误后重新拉取。
    fake.data.lock().unwrap().watch_error = None;
    fake.data.lock().unwrap().watch_states = vec![watch_state(8, "Recovered", "feature/ok")];
    assert!(hub.poll_notifications());
    wait_until("watch recovered", Duration::from_secs(10), || {
        !hub.snapshot().notifications_loading && !hub.snapshot().notifications.is_empty()
    });
    assert!(hub.snapshot().notifications_error.is_none());
    assert_eq!(hub.snapshot().notifications.len(), 4);
}

// ---------------------------------------------------------------------------
// PrHub + PR 面板：checks rerun（确认后才发请求，成功后刷新）
// ---------------------------------------------------------------------------

#[test]
fn hub_rerun_checks_plans_requests_and_refreshes() {
    let repo = TestRepo::new("rerun-hub");
    let mut data = FakeData::default();
    let pr = make_pr(
        7,
        "Rerun me",
        "open",
        false,
        "feature/rerun",
        "ShiningRay/bosk",
    );
    data.open = vec![pr.clone()];
    data.details.insert(7, make_detail(pr));
    data.checks.insert(
        "head7".into(),
        CheckStatus::from_check_runs(rerun_check_runs()),
    );
    let fake = FakeNotifyApi::new(data);
    let (hub, _session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);
    hub.select_pr(7);
    wait_until("detail + checks loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(7)
            && snap.detail.is_some()
            && snap.checks.is_some()
            && !snap.detail_loading
            && !snap.checks_loading
    });

    // 失败 checks：workflow run rerun-failed-jobs + check-run rerequest。
    assert!(hub.rerun_checks(RerunMode::FailedOnly));
    wait_until("rerun failed report", Duration::from_secs(10), || {
        hub.snapshot()
            .action_result
            .as_ref()
            .is_some_and(|report| report.action == PrActionKind::RerunChecks)
            && !hub.snapshot().write_busy
    });
    let report = hub.snapshot().action_result.clone().unwrap();
    assert!(report.success, "{}", report.message);
    assert!(
        report.message.contains("已发送 2 个 rerun 请求"),
        "{}",
        report.message
    );
    assert_eq!(
        fake.request_batches()[0],
        vec![
            RerunRequest::WorkflowRerun {
                run_id: 500,
                failed_only: true
            },
            RerunRequest::CheckRunRerequest { check_run_id: 21 },
        ]
    );
    // 成功后刷新 checks（重新请求 detail/checks）。
    wait_until("rerun refreshed checks", Duration::from_secs(10), || {
        let calls = fake.calls();
        calls
            .iter()
            .filter(|call| call.as_str() == "checks:head7")
            .count()
            >= 2
            && !hub.snapshot().detail_loading
            && !hub.snapshot().checks_loading
    });

    // 全部 checks：workflow run /rerun（failed_only=false）。
    hub.select_pr(7);
    wait_until("checks reloaded for all", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.checks.is_some() && !snap.checks_loading && !snap.write_busy
    });
    assert!(hub.rerun_checks(RerunMode::All));
    wait_until("rerun all report", Duration::from_secs(10), || {
        hub.snapshot()
            .action_result
            .as_ref()
            .is_some_and(|report| report.action == PrActionKind::RerunChecks && report.success)
            && !hub.snapshot().write_busy
    });
    assert_eq!(
        fake.request_batches()[1],
        vec![
            RerunRequest::WorkflowRerun {
                run_id: 500,
                failed_only: false
            },
            RerunRequest::CheckRunRerequest { check_run_id: 21 },
        ]
    );

    // 错误路径：报告失败 + 分类，不伪造成成功。
    fake.data.lock().unwrap().rerun_error = Some(GitHubError::Http {
        status: 403,
        message: "Resource not accessible by integration".into(),
    });
    hub.select_pr(7);
    wait_until(
        "checks reloaded before error",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            snap.checks.is_some() && !snap.checks_loading && !snap.write_busy
        },
    );
    assert!(hub.rerun_checks(RerunMode::FailedOnly));
    wait_until("rerun error report", Duration::from_secs(10), || {
        hub.snapshot()
            .action_result
            .as_ref()
            .is_some_and(|report| report.action == PrActionKind::RerunChecks)
            && !hub.snapshot().write_busy
    });
    let report = hub.snapshot().action_result.clone().unwrap();
    assert!(!report.success);
    assert!(report.error_kind.is_some());
    assert!(report.message.contains("权限不足"), "{}", report.message);
}

#[gpui_kit::test]
fn pr_panel_rerun_requires_confirmation_then_refreshes(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("rerun-ui");
    let mut data = FakeData::default();
    let pr = make_pr(
        7,
        "Rerun me",
        "open",
        false,
        "feature/rerun",
        "ShiningRay/bosk",
    );
    data.open = vec![pr.clone()];
    data.details.insert(7, make_detail(pr));
    data.checks.insert(
        "head7".into(),
        CheckStatus::from_check_runs(rerun_check_runs()),
    );
    let fake = FakeNotifyApi::new(data);
    let (hub, session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);
    hub.select_pr(7);
    wait_until("pr7 detail/checks ready", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(7)
            && snap.detail.is_some()
            && snap.checks.is_some()
            && !snap.detail_loading
            && !snap.checks_loading
            && !snap.diff_loading
    });
    session.attach_pr_hub(Arc::clone(&hub));

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        PullRequestPanel::with_session(window, cx, Arc::clone(&session))
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    let handle = window_handle.expect("window handle");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render rerun controls");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-rerun-failed")))
                .visible(),
            "rerun failed chip visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-rerun-all")))
                .visible(),
            "rerun all chip visible"
        );
    })
    .expect("find rerun controls");

    // 点击打开确认框：此时不得调用 rerun API。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-rerun-failed")), cx);
    })
    .expect("click rerun failed");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).dialog_kind(),
            Some(PrDialogKind::RerunChecks)
        );
    });
    assert!(
        fake.request_batches().is_empty(),
        "opening dialog must not send rerun"
    );
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render rerun dialog");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-rerun-plan")))
                .visible(),
            "rerun plan summary visible before confirmation"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-dialog-confirm")))
                .visible(),
            "confirm visible"
        );
    })
    .expect("find rerun dialog");

    // 切换到“全部 checks”并显式确认。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("pr-dialog-rerun-all")),
            cx,
        );
    })
    .expect("toggle rerun mode");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render rerun dialog all");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm rerun");
    wait_until("rerun recorded", Duration::from_secs(10), || {
        fake.calls().iter().any(|call| call.starts_with("rerun:"))
            && hub
                .snapshot()
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::RerunChecks && report.success)
    });
    wait_until("rerun refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.detail_loading && !snap.checks_loading
    });
    assert_eq!(
        fake.request_batches()[0],
        vec![
            RerunRequest::WorkflowRerun {
                run_id: 500,
                failed_only: false
            },
            RerunRequest::CheckRunRerequest { check_run_id: 21 },
        ]
    );
    assert!(
        fake.calls()
            .iter()
            .filter(|call| call.as_str() == "checks:head7")
            .count()
            >= 2,
        "checks must refresh after successful rerun"
    );
}

// ---------------------------------------------------------------------------
// 分支清理：squash/rebase 匹配 + 本地删除（显式确认） + UI
// ---------------------------------------------------------------------------

fn cleanup_fake_data() -> FakeData {
    let squash = make_pr(
        10,
        "Squash merged",
        "closed",
        true,
        "feature/squash",
        "ShiningRay/bosk",
    );
    let rebase = make_pr(
        11,
        "Rebase merged",
        "closed",
        true,
        "feature/rebase",
        "ShiningRay/bosk",
    );
    let open = make_pr(
        12,
        "Still open",
        "open",
        false,
        "feature/keep",
        "ShiningRay/bosk",
    );
    FakeData {
        open: vec![open],
        merged: vec![squash, rebase],
        ..FakeData::default()
    }
}

#[test]
fn hub_branch_cleanup_matches_squash_rebase_and_deletes_only_after_confirm() {
    let repo = TestRepo::new("cleanup-hub");
    repo.create_branch("feature/squash", "squash.txt", "squash\n");
    repo.create_branch("feature/rebase", "rebase.txt", "rebase\n");
    repo.create_branch("feature/keep", "keep.txt", "keep\n");
    let fake = FakeNotifyApi::new(cleanup_fake_data());
    let (hub, _session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);

    assert!(hub.ensure_branch_cleanup_loaded());
    wait_until("cleanup loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.cleanup.is_some() && !snap.cleanup_loading
    });
    let items = hub.snapshot().cleanup.clone().unwrap();
    let find = |name: &str| {
        items
            .iter()
            .find(|item| item.branch == name)
            .expect("branch row")
            .clone()
    };
    let squash = find("feature/squash");
    assert!(squash.merged, "squash merge PR must mark branch merged");
    assert_eq!(squash.suggestion.label(), "建议清理（PR 已合并）");
    assert_eq!(squash.merged_pr.as_ref().map(|pr| pr.number), Some(10));
    assert_eq!(squash.pr_label(), "#10 merged");
    let rebase = find("feature/rebase");
    assert!(rebase.merged, "rebase merge PR must mark branch merged");
    assert_eq!(rebase.merged_pr.as_ref().map(|pr| pr.number), Some(11));
    let keep = find("feature/keep");
    assert!(!keep.merged);
    assert_eq!(keep.pr_label(), "#12 open");
    assert_eq!(keep.suggestion.label(), "保留");
    let main = find("main");
    assert!(main.is_current);
    assert_eq!(main.suggestion.label(), "当前分支");
    assert!(main.is_protected);

    // 当前分支 / 受保护分支：拒绝删除，不执行任何 git 删除。
    assert!(!hub.delete_local_branch("main"));
    let report = hub.snapshot().action_result.clone().unwrap();
    assert!(!report.success);
    assert_eq!(report.action, PrActionKind::DeleteLocalBranch);
    assert!(repo.branch_exists("main"));
    assert!(!hub.select_cleanup_branch(Some("does-not-exist")));

    // 选中 squash 分支并显式确认删除：真实 git 分支被删除，列表同步移除。
    assert!(hub.select_cleanup_branch(Some("feature/squash")));
    assert_eq!(
        hub.snapshot()
            .selected_cleanup_item()
            .map(|item| item.branch.as_str()),
        Some("feature/squash")
    );
    assert!(hub.delete_local_branch("feature/squash"));
    wait_until("branch deleted report", Duration::from_secs(10), || {
        hub.snapshot().action_result.as_ref().is_some_and(|report| {
            report.action == PrActionKind::DeleteLocalBranch && report.success
        }) && !hub.snapshot().write_busy
    });
    let report = hub.snapshot().action_result.clone().unwrap();
    assert!(
        report.message.contains("已删除本地分支 feature/squash"),
        "{}",
        report.message
    );
    assert!(!repo.branch_exists("feature/squash"));
    assert!(repo.branch_exists("feature/rebase"));
    assert!(repo.branch_exists("feature/keep"));
    let remaining = hub.snapshot().cleanup.clone().unwrap();
    assert!(!remaining.iter().any(|item| item.branch == "feature/squash"));
    assert!(hub.snapshot().cleanup_selected.is_none());
    // 未合并分支也可在显式确认后强制删除（-D），且仅删除本地分支。
    assert!(hub.delete_local_branch("feature/keep"));
    wait_until("unmerged branch deleted", Duration::from_secs(10), || {
        hub.snapshot().action_result.as_ref().is_some_and(|report| {
            report.action == PrActionKind::DeleteLocalBranch
                && report.success
                && report.message.contains("feature/keep")
        })
    });
    assert!(!repo.branch_exists("feature/keep"));
}

#[gpui_kit::test]
fn pr_panel_branch_cleanup_view_confirms_before_local_delete(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("cleanup-ui");
    repo.create_branch("feature/squash", "squash.txt", "squash\n");
    repo.create_branch("feature/keep", "keep.txt", "keep\n");
    let fake = FakeNotifyApi::new(cleanup_fake_data());
    let (hub, session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);
    session.attach_pr_hub(Arc::clone(&hub));

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        PullRequestPanel::with_session(window, cx, Arc::clone(&session))
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    let handle = window_handle.expect("window handle");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render PR panel");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-view-cleanup")))
                .visible(),
            "branch cleanup view toggle visible"
        );
    })
    .expect("find view toggle");

    // 切到分支清理视图（首次懒加载）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-view-cleanup")), cx);
    })
    .expect("click cleanup view");
    wait_until("cleanup loaded in panel", Duration::from_secs(10), || {
        cx.update_entity(&panel, |panel, cx| {
            panel.poll(cx);
        });
        cx.read(|cx| {
            panel
                .read(cx)
                .cleanup_items()
                .is_some_and(|items| items.iter().any(|item| item.branch == "feature/squash"))
        })
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render cleanup view");
    let squash_row = cx.read(|cx| {
        assert_eq!(panel.read(cx).view_mode(), PrViewMode::BranchCleanup);
        let items = panel.read(cx).cleanup_items().unwrap();
        items
            .iter()
            .position(|item| item.branch == "feature/squash")
            .expect("squash row")
    });
    let row_id = format!("pr-cleanup-row-{squash_row}");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from(row_id.clone())))
                .visible(),
            "cleanup row visible in virtual list"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-cleanup-refresh")))
                .visible(),
            "cleanup refresh visible"
        );
    })
    .expect("find cleanup rows");
    // 点击行选中分支 → 删除按钮可点。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from(format!("pr-cleanup-row-{squash_row}"))),
            cx,
        );
    })
    .expect("click cleanup row");
    cx.read(|cx| {
        assert_eq!(
            panel
                .read(cx)
                .selected_cleanup_item()
                .map(|item| item.branch),
            Some("feature/squash".to_string())
        );
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render cleanup selection");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-cleanup-delete")), cx);
    })
    .expect("click delete selected");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).dialog_kind(),
            Some(PrDialogKind::DeleteBranch)
        );
    });
    // 打开确认框尚未删除：真实 git 分支仍在。
    assert!(
        repo.branch_exists("feature/squash"),
        "dialog must not auto delete"
    );
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render delete branch dialog");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from(
                    "pr-delete-branch-command"
                )))
                .visible(),
            "delete command shown in confirm dialog"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-dialog-confirm")))
                .visible(),
            "confirm button visible"
        );
    })
    .expect("find delete dialog");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm delete branch");
    wait_until(
        "branch deleted from UI confirm",
        Duration::from_secs(10),
        || {
            hub.snapshot().action_result.as_ref().is_some_and(|report| {
                report.action == PrActionKind::DeleteLocalBranch
                    && report.success
                    && report.message.contains("feature/squash")
            }) && !hub.snapshot().write_busy
        },
    );
    assert!(!repo.branch_exists("feature/squash"));
    assert!(repo.branch_exists("feature/keep"));
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render after delete");
    cx.read(|cx| {
        assert!(
            !panel
                .read(cx)
                .cleanup_items()
                .unwrap()
                .iter()
                .any(|item| item.branch == "feature/squash"),
            "deleted branch removed from cleanup list"
        );
    });
}

// ---------------------------------------------------------------------------
// Workbench：通知中心徽标/列表/点击跳转 + My Work 收件箱
// ---------------------------------------------------------------------------

fn workbench_settings(cx: &mut TestAppContext, state_dir: &Path) {
    let store = SettingsStore::new(state_dir, None);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal { store });
    });
}

fn install_hub_factory(
    cx: &mut TestAppContext,
    make_for: impl Fn(&Path) -> Arc<FakeNotifyApi> + Send + Sync + 'static,
) {
    let make_for = Arc::new(make_for);
    let factory: PrHubFactory = Arc::new(move |path, engine| {
        let repo_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".to_string());
        let fake = make_for(path);
        let hub = PrHub::new_with_api(
            engine,
            path.to_path_buf(),
            fake as Arc<dyn PrApi>,
            GitHubRemote {
                host: GitHubHost::github_com(),
                owner: "ShiningRay".to_string(),
                repo: repo_name.clone(),
            },
            vec![format!("ShiningRay/{repo_name}")],
            "origin",
            PrOptions {
                auto_refresh: Duration::ZERO,
                notification_poll: Duration::ZERO,
                ..PrOptions::default()
            },
        );
        hub.update_account("github.com".to_string(), "me".to_string());
        hub
    });
    cx.update(|cx| {
        cx.set_global(PrHubFactoryOverride {
            factory: Some(factory),
        });
    });
}

struct FakeMyWorkApi {
    items: Mutex<Vec<MyWorkItem>>,
    calls: Mutex<usize>,
    error: Mutex<Option<GitHubError>>,
}

impl FakeMyWorkApi {
    fn new(items: Vec<MyWorkItem>) -> Self {
        Self {
            items: Mutex::new(items),
            calls: Mutex::new(0),
            error: Mutex::new(None),
        }
    }
}

impl MyWorkApi for FakeMyWorkApi {
    fn my_work(&self) -> Result<Vec<MyWorkItem>, GitHubError> {
        *self.calls.lock().unwrap() += 1;
        if let Some(err) = self
            .error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return Err(err);
        }
        Ok(self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }
}

fn my_work_item(repo: &str, number: u64, title: &str, categories: &[MyWorkCategory]) -> MyWorkItem {
    MyWorkItem {
        repo: repo.to_string(),
        number,
        title: title.to_string(),
        state: "open".to_string(),
        draft: false,
        merged: false,
        author: Some("me".to_string()),
        head_ref: Some(format!("feature/{number}")),
        base_ref: Some("main".to_string()),
        html_url: format!("https://github.com/{repo}/pull/{number}"),
        updated_at: Some("2027-01-02T00:00:00Z".to_string()),
        review_decision: Some("REVIEW_REQUIRED".to_string()),
        checks_state: Some(CheckState::Success),
        categories: categories.to_vec(),
    }
}

#[gpui_kit::test]
fn workbench_notification_center_click_and_my_work_inbox(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("wb-inbox-a");
    let repo_b = TestRepo::new("wb-inbox-b");
    let state_dir = std::env::temp_dir().join(format!(
        "bosk-notify-inbox-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    workbench_settings(cx, &state_dir);
    let name_b = repo_b
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let name_a = repo_a
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let name_b_factory = name_b.clone();
    install_hub_factory(cx, move |path| {
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        if file_name == name_b_factory {
            let pr = make_pr(
                7,
                "Notify me",
                "open",
                false,
                "feature/notify",
                "ShiningRay/bosk",
            );
            FakeNotifyApi::new(FakeData {
                open: vec![pr.clone()],
                details: {
                    let mut map = HashMap::new();
                    map.insert(7, make_detail(pr));
                    map
                },
                watch_states: vec![watch_state(7, "Notify me", "feature/notify")],
                ..FakeData::default()
            })
        } else {
            FakeNotifyApi::new(FakeData::default())
        }
    });
    let layout_store = LayoutStore::new(&state_dir);
    let mut window_handle = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        WorkbenchView::new(
            layout_store,
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = window_handle.expect("window handle");
    for ix in 0..2 {
        let hub = cx.read(|cx| view.read(cx).pr_hub_at(ix).expect("hub"));
        wait_hub_ready(&hub);
        hub.poll_notifications();
    }
    let hub_b = cx.read(|cx| view.read(cx).pr_hub_at(1).expect("hub b"));
    wait_until("repo b notifications", Duration::from_secs(10), || {
        !hub_b.snapshot().notifications_loading && !hub_b.snapshot().notifications.is_empty()
    });
    // 注入 My Work fake hub（含一个已打开仓库条目 + 一个未打开仓库条目）。
    let my_work_fake = Arc::new(FakeMyWorkApi::new(vec![
        my_work_item(
            &format!("ShiningRay/{name_a}"),
            21,
            "My open PR",
            &[MyWorkCategory::Authored],
        ),
        my_work_item(
            "ShiningRay/unopened",
            22,
            "Review request in other repo",
            &[MyWorkCategory::ReviewRequested, MyWorkCategory::Assigned],
        ),
    ]));
    cx.update_entity(&view, |view, cx| {
        view.set_my_work_hub(MyWorkHub::new_with_api(
            Arc::clone(&my_work_fake) as Arc<dyn MyWorkApi>,
            "me",
            MyWorkOptions {
                auto_refresh: Duration::ZERO,
                api_factory: None,
            },
        ));
        assert_eq!(view.total_unread_notifications(), 4);
        assert!(view.poll_background(cx));
        cx.notify();
    });
    assert_eq!(cx.read(|cx| view.read(cx).active_tab()), 0);

    // 渲染标签栏：通知徽标 / My Work 按钮可见。
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render workbench");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from(
                    "workbench-notifications"
                )))
                .visible(),
            "notification bell visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("workbench-my-work")))
                .visible(),
            "My Work button visible"
        );
    })
    .expect("find workbench buttons");

    // 点击通知按钮 → 打开通知中心并手动轮询（已观测快照不重复产生事件）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("workbench-notifications")),
            cx,
        );
    })
    .expect("open notification center");
    cx.read(|cx| assert!(view.read(cx).show_notifications()));
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render notification center");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("notification-row-0")))
                .visible(),
            "notification row visible in virtual list"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from(
                    "workbench-notifications-read-all"
                )))
                .visible(),
            "read-all button visible"
        );
    })
    .expect("find notification center controls");
    // 点击通知行 → 切到 tab 1（repo-b）+ 选中 PR #7 + 标已读 + 关闭浮层。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("notification-row-0")),
            cx,
        );
    })
    .expect("click notification row");
    wait_until(
        "notification click jumped to PR 7",
        Duration::from_secs(10),
        || {
            cx.read(|cx| {
                let view = view.read(cx);
                view.active_tab() == 1
                    && view
                        .pr_hub_at(1)
                        .is_some_and(|hub| hub.snapshot().selected == Some(7))
                    && !view.show_notifications()
            })
        },
    );
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(
            view.total_unread_notifications(),
            3,
            "click marks the clicked event read (other 3 remain unread)"
        );
        assert!(
            view.workspace_notice()
                .is_some_and(|notice| notice.contains("已跳转到") && notice.contains("#7")),
            "{:?}",
            view.workspace_notice()
        );
        let hub_b = view.pr_hub_at(1).unwrap();
        let snap = hub_b.snapshot();
        assert_eq!(snap.selected, Some(7));
        assert_eq!(
            snap.notifications.iter().filter(|event| event.read).count(),
            1,
            "clicked notification is marked read"
        );
    });

    // 点击 My Work 按钮 → 后台拉取（单次 GraphQL fake）→ 列表与筛选。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("workbench-my-work")), cx);
    })
    .expect("open my work");
    let my_work_hub = cx.read(|cx| view.read(cx).my_work_hub().unwrap().clone());
    wait_until("my work loaded", Duration::from_secs(10), || {
        let snap = my_work_hub.snapshot();
        snap.phase == MyWorkPhase::Ready && !snap.loading
    });
    cx.update_entity(&view, |view, cx| {
        view.poll_background(cx);
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render my work");
    cx.update_window(handle, |_root, window, _cx| {
        for id in [
            "workbench-my-work-filter-all",
            "workbench-my-work-filter-authored",
            "workbench-my-work-filter-review_requested",
            "workbench-my-work-filter-assigned",
            "my-work-row-0",
        ] {
            assert!(
                window
                    .find(ElementId::Name(SharedString::from(id)))
                    .visible(),
                "my work control {id} visible"
            );
        }
    })
    .expect("find my work controls");
    // 筛选：Assigned → 只剩未打开仓库的那条（#22）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("workbench-my-work-filter-assigned")),
            cx,
        );
    })
    .expect("filter assigned");
    cx.read(|cx| {
        let snap = view.read(cx).my_work_snapshot().unwrap();
        assert_eq!(snap.filter, MyWorkFilter::Assigned);
        let filtered = snap.filtered_items();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].number, 22);
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render filtered my work");
    // 点击未打开仓库条目 → 明确提示（不静默失败，浮层保持打开）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("my-work-row-0")), cx);
    })
    .expect("click unopened repo item");
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(
            view.show_my_work(),
            "overlay stays open when repo not opened"
        );
        assert!(
            view.workspace_notice()
                .is_some_and(|notice| notice.contains("未在 workbench 打开")),
            "{:?}",
            view.workspace_notice()
        );
    });
    // 切回 All → 点击本仓库条目 #21 → 选中 PR #21 并关闭浮层。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("workbench-my-work-filter-all")),
            cx,
        );
    })
    .expect("filter all");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render all items");
    let row_of_repo_a = cx.read(|cx| {
        view.read(cx)
            .my_work_snapshot()
            .unwrap()
            .filtered_items()
            .iter()
            .position(|item| item.number == 21)
            .expect("item 21 present")
    });
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from(format!("my-work-row-{row_of_repo_a}"))),
            cx,
        );
    })
    .expect("click opened repo item");
    wait_until(
        "my work click selected PR 21",
        Duration::from_secs(10),
        || {
            cx.read(|cx| {
                let view = view.read(cx);
                view.active_tab() == 0
                    && view
                        .pr_hub_at(0)
                        .is_some_and(|hub| hub.snapshot().selected == Some(21))
                    && !view.show_my_work()
            })
        },
    );
    let calls = *my_work_fake.calls.lock().unwrap();
    assert!(calls >= 1, "My Work API called at least once");
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn my_work_hub_handles_not_connected_and_error_state() {
    // 生产路径：无 token 的 MemoryTokenStore → NotConnected；不触碰真实 keychain。
    let hub = MyWorkHub::new_production(
        Arc::new(github::MemoryTokenStore::new()),
        "github.com",
        "",
        MyWorkOptions::default(),
    );
    hub.activate();
    assert!(hub.refresh());
    wait_until("not connected", Duration::from_secs(10), || {
        matches!(hub.snapshot().phase, MyWorkPhase::NotConnected { .. })
    });
    assert!(matches!(
        hub.snapshot().phase,
        MyWorkPhase::NotConnected { ref host } if host == "github.com"
    ));

    // fake API 错误 → Error 阶段 + 错误信息；筛选不触发网络。
    let fake = Arc::new(FakeMyWorkApi::new(vec![]));
    *fake.error.lock().unwrap() = Some(GitHubError::AuthExpired);
    let hub = MyWorkHub::new_with_api(
        Arc::clone(&fake) as Arc<dyn MyWorkApi>,
        "me",
        MyWorkOptions::default(),
    );
    assert!(hub.refresh());
    wait_until("my work error", Duration::from_secs(10), || {
        matches!(hub.snapshot().phase, MyWorkPhase::Error(_))
    });
    let snap = hub.snapshot();
    assert!(
        snap.error
            .as_deref()
            .is_some_and(|err| err.contains("认证"))
    );
    assert!(snap.items.is_empty());
    hub.set_filter(MyWorkFilter::Authored);
    assert_eq!(hub.snapshot().filter, MyWorkFilter::Authored);
    assert_eq!(*fake.calls.lock().unwrap(), 1, "filter is client-side only");
}

// ---------------------------------------------------------------------------
// Commit Graph `#123` 链接
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn commit_graph_renders_issue_links_only_for_github_remote(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("commit-links");
    repo.commit_on_main("fix: close #123 and #456");
    let fake = FakeNotifyApi::new(FakeData::default());
    let (hub, session) = make_hub(&repo, Arc::clone(&fake), "ShiningRay/bosk", test_options());
    wait_hub_ready(&hub);
    session.attach_pr_hub(Arc::clone(&hub));
    session
        .ensure_stream_started()
        .expect("start commit stream");
    wait_until("commits loaded", Duration::from_secs(10), || {
        session.session().commit_snapshot().rows().len() >= 2
            && session.session().commit_snapshot().is_complete()
    });

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        CommitListPanel::with_session(window, cx, Arc::clone(&session))
    });
    cx.update_entity(&panel, |panel, cx| {
        let view = panel.graph_view_mut().expect("graph view");
        view.refresh(cx);
        // 确保 PR Hub 快照已应用（Ready → GitHub remote）。
        view.poll_pr(cx);
    });
    let handle = window_handle.expect("window handle");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render commit graph");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("commit-issue-link-0-1")))
                .visible(),
            "#123 link clickable in commit row (segment 1)"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("commit-issue-link-0-3")))
                .visible(),
            "#456 link clickable in commit row (segment 3)"
        );
    })
    .expect("find commit issue links");
    // 点击 `#123` 链接：打开对应 GitHub issue/PR URL（#68）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("commit-issue-link-0-1")),
            cx,
        );
    })
    .expect("click #123 link");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/ShiningRay/bosk/issues/123")
    );
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("commit-issue-link-0-3")),
            cx,
        );
    })
    .expect("click #456 link");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/ShiningRay/bosk/issues/456")
    );

    // 仅 GitHub remote 生效：Ready(github.com / GHE) 解析基址；其它阶段 None。
    let github = PrPhase::Ready {
        host: "github.com".to_string(),
        full_name: "ShiningRay/bosk".to_string(),
        remote_name: "origin".to_string(),
    };
    assert_eq!(
        issue_base_from_phase(&github),
        Some((
            "https://github.com".to_string(),
            "ShiningRay".to_string(),
            "bosk".to_string()
        ))
    );
    let ghe = PrPhase::Ready {
        host: "ghe.example.com".to_string(),
        full_name: "org/repo".to_string(),
        remote_name: "origin".to_string(),
    };
    assert_eq!(
        issue_base_from_phase(&ghe),
        Some((
            "https://ghe.example.com".to_string(),
            "org".to_string(),
            "repo".to_string()
        ))
    );
    assert_eq!(
        issue_base_from_phase(&PrPhase::NoGithubRemote {
            detail: "no github".into()
        }),
        None
    );
    assert_eq!(
        issue_base_from_phase(&PrPhase::NotConnected {
            host: "github.com".into()
        }),
        None
    );
    assert_eq!(issue_base_from_phase(&PrPhase::Initializing), None);
    assert_eq!(issue_base_from_phase(&PrPhase::Error("x".into())), None);
}
