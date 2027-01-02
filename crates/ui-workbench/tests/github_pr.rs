//! GitHub PR 面板集成测试（issue #66 验收）：
//! - fake `PrApi` + 真实 git 仓库（remote URL / 分支）覆盖：PR 列表过滤、
//!   分支 ↔ PR 匹配（含 fork PR base/head）、详情 / checks / diff、大 patch
//!   降级、rate limit、无 GitHub remote、未连接 keychain 提示与重试；
//! - GPUI 面板：过滤按钮 / 刷新按钮 / 选中 PR 详情 + checks + diff（Split/
//!   Unified 切换）/ 侧栏分支行 PR 徽标 + 点击选中 / Commit Graph 状态栏徽标；
//! - 只读：`PrApi` trait 不含任何写方法，API 调用日志只包含 list/branch/
//!   detail/checks/files。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use github::{
    BranchRef, CheckRun, CheckState, CheckStatus, GitHubError, GitHubHost, Label, MemoryTokenStore,
    Milestone, PrFilter, PullRequest, PullRequestDetail, PullRequestFile, PullRequestFiles,
    RepositoryRef, SecretToken, TokenStore, User, save_host_token,
};
use gpui_kit::component::dock::{DockArea, DockSkin};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, SharedString, TestAppContext};
use ui_workbench::commit_graph::CommitGraphSession;
use ui_workbench::github_pr::{
    GitHubRemote, PrApi, PrApiFactory, PrConfig, PrHub, PrOptions, PrPhase, check_state_color_u32,
};
use ui_workbench::panels::{CommitListPanel, PullRequestPanel, SidebarPanel};
use ui_workbench::{
    LayoutStore, PrPanelRegistry, STATE_VERSION, SettingsGlobal, SettingsStore, activate_pr_panel,
    install_default_layout, register_workbench_panels,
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
            "bosk-github-pr-it-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        git(&path, &["config", "core.autocrlf", "false"]);
        std::fs::write(path.join("README.md"), "# test\n").expect("write readme");
        git(&path, &["add", "."]);
        git(&path, &["commit", "-m", "base commit", "-q"]);
        Self { path }
    }

    fn add_remote(&self, name: &str, url: &str) {
        git(&self.path, &["remote", "add", name, url]);
    }

    fn checkout_new_branch(&self, branch: &str) {
        git(&self.path, &["checkout", "-b", branch]);
        std::fs::write(self.path.join("feature.txt"), format!("{branch}\n")).expect("write");
        git(&self.path, &["add", "."]);
        git(&self.path, &["commit", "-m", "feature commit", "-q"]);
    }

    fn session(&self) -> Arc<CommitGraphSession> {
        Arc::new(CommitGraphSession::open(&self.path).expect("open repo"))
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
    });
}

// ---------------------------------------------------------------------------
// fake PrApi（内存数据 + 调用记录 + 错误注入）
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
    list_error: Option<GitHubError>,
    detail_error: Option<GitHubError>,
    checks_error: Option<GitHubError>,
    files_error: Option<GitHubError>,
}

struct FakePrApi {
    data: Mutex<FakeData>,
    calls: Mutex<Vec<String>>,
}

impl FakePrApi {
    fn new(data: FakeData) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(data),
            calls: Mutex::new(Vec::new()),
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
}

impl PrApi for FakePrApi {
    fn list_pull_requests(&self, filter: PrFilter) -> Result<Vec<PullRequest>, GitHubError> {
        self.record(format!("list:{}", filter.as_str()));
        let data = self
            .data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(err) = &data.list_error {
            return Err(err.clone());
        }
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
        if let Some(err) = &data.detail_error {
            return Err(err.clone());
        }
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
        if let Some(err) = &data.checks_error {
            return Err(err.clone());
        }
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
        if let Some(err) = &data.files_error {
            return Err(err.clone());
        }
        Ok(data.files.get(&number).cloned().unwrap_or_default())
    }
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

#[allow(clippy::too_many_arguments)]
fn make_pr(
    number: u64,
    title: &str,
    state: &str,
    draft: bool,
    merged: bool,
    head_branch: &str,
    head_repo: &str,
    base_repo: &str,
    author: &str,
    comments: u64,
    updated_at: &str,
) -> PullRequest {
    PullRequest {
        number,
        title: title.to_string(),
        state: state.to_string(),
        draft,
        merged,
        merged_at: merged.then(|| "2027-01-02T03:04:05Z".to_string()),
        user: Some(User {
            login: author.to_string(),
            ..User::default()
        }),
        head: Some(BranchRef {
            ref_name: head_branch.to_string(),
            sha: format!("headsha{number}"),
            label: Some(format!(
                "{}:{head_branch}",
                head_repo.split('/').next().unwrap_or("")
            )),
            repo: Some(repo_ref(head_repo, head_repo != base_repo)),
        }),
        base: Some(BranchRef {
            ref_name: "main".to_string(),
            sha: "basesha".to_string(),
            label: Some(format!(
                "{}:main",
                base_repo.split('/').next().unwrap_or("")
            )),
            repo: Some(repo_ref(base_repo, false)),
        }),
        html_url: format!("https://github.com/{base_repo}/pull/{number}"),
        body: Some(format!("Body of PR #{number}")),
        created_at: Some("2027-01-01T00:00:00Z".to_string()),
        updated_at: Some(updated_at.to_string()),
        labels: vec![
            Label {
                id: Some(1),
                name: "area:ui".to_string(),
                color: Some("1d76db".to_string()),
                description: None,
            },
            Label {
                id: Some(2),
                name: "bug".to_string(),
                color: Some("d73a4a".to_string()),
                description: None,
            },
        ],
        comments,
        review_comments: 1,
    }
}

fn make_detail(pr: PullRequest) -> PullRequestDetail {
    PullRequestDetail {
        pull: pr,
        additions: Some(12),
        deletions: Some(3),
        changed_files: Some(2),
        mergeable: Some(true),
        mergeable_state: Some("clean".to_string()),
        requested_reviewers: vec![User {
            login: "reviewer-bob".to_string(),
            ..User::default()
        }],
        assignees: vec![User {
            login: "assignee-carol".to_string(),
            ..User::default()
        }],
        milestone: Some(Milestone {
            id: Some(9),
            number: Some(1),
            title: "v1.0".to_string(),
            state: Some("open".to_string()),
        }),
    }
}

fn sample_checks(head_sha: &str) -> CheckStatus {
    assert_eq!(head_sha, "headsha66");
    let runs = vec![
        CheckRun {
            id: Some(1),
            name: "build".to_string(),
            status: "completed".to_string(),
            conclusion: Some("success".to_string()),
            details_url: None,
            html_url: Some("https://github.com/ShiningRay/bosk/runs/1".to_string()),
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(2),
            name: "test".to_string(),
            status: "in_progress".to_string(),
            conclusion: None,
            details_url: None,
            html_url: Some("https://github.com/ShiningRay/bosk/runs/2".to_string()),
            started_at: None,
            completed_at: None,
        },
        CheckRun {
            id: Some(3),
            name: "lint".to_string(),
            status: "completed".to_string(),
            conclusion: Some("failure".to_string()),
            details_url: Some("https://ci.example/3".to_string()),
            html_url: None,
            started_at: None,
            completed_at: None,
        },
    ];
    CheckStatus::from_check_runs(runs)
}

fn sample_files() -> PullRequestFiles {
    PullRequestFiles {
        files: vec![
            PullRequestFile {
                filename: "src/lib.rs".to_string(),
                status: "modified".to_string(),
                additions: 2,
                deletions: 1,
                changes: 3,
                patch: Some(
                    "@@ -1,2 +1,3 @@\n line1\n-old line\n+new line\n+extra line\n".to_string(),
                ),
                previous_filename: None,
                sha: None,
                blob_url: None,
                raw_url: None,
            },
            PullRequestFile {
                filename: "docs/new.md".to_string(),
                status: "added".to_string(),
                additions: 1,
                deletions: 0,
                changes: 1,
                patch: Some("@@ -0,0 +1 @@\n+# new doc\n".to_string()),
                previous_filename: None,
                sha: None,
                blob_url: None,
                raw_url: None,
            },
            PullRequestFile {
                filename: "assets/logo.png".to_string(),
                status: "added".to_string(),
                additions: 0,
                deletions: 0,
                changes: 0,
                patch: None,
                previous_filename: None,
                sha: None,
                blob_url: None,
                raw_url: None,
            },
        ],
        truncated: false,
    }
}

fn base_fake_data() -> FakeData {
    let open1 = make_pr(
        1,
        "Open PR",
        "open",
        false,
        false,
        "feature/x",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
        "alice",
        5,
        "2027-01-02T04:05:06Z",
    );
    let draft2 = make_pr(
        2,
        "Draft PR",
        "open",
        true,
        false,
        "feature/draft",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
        "bob",
        1,
        "2027-01-03T04:05:06Z",
    );
    let merged3 = make_pr(
        3,
        "Merged PR",
        "closed",
        false,
        true,
        "feature/merged",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
        "carol",
        4,
        "2027-01-04T04:05:06Z",
    );
    let closed4 = make_pr(
        4,
        "Closed PR",
        "closed",
        false,
        false,
        "feature/closed",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
        "dave",
        0,
        "2027-01-05T04:05:06Z",
    );
    let fork66 = make_pr(
        66,
        "Fork PR for feature branch",
        "open",
        false,
        false,
        "feature/fork",
        "contributor/bosk",
        "ShiningRay/bosk",
        "contributor",
        2,
        "2027-01-06T04:05:06Z",
    );
    let mut details = HashMap::new();
    details.insert(1, make_detail(open1.clone()));
    details.insert(66, make_detail(fork66.clone()));
    let mut checks = HashMap::new();
    checks.insert("headsha66".to_string(), sample_checks("headsha66"));
    let mut files = HashMap::new();
    files.insert(66, sample_files());
    files.insert(1, sample_files());
    let mut branch_prs = HashMap::new();
    branch_prs.insert("feature/x".to_string(), vec![open1.clone(), fork66.clone()]);
    branch_prs.insert("feature/fork".to_string(), vec![fork66.clone()]);
    FakeData {
        // Open 列表包含 draft（与 GitHub Open 视图一致）。
        open: vec![open1.clone(), draft2.clone(), fork66],
        draft: vec![draft2],
        merged: vec![merged3],
        closed: vec![closed4],
        branch_prs,
        details,
        checks,
        files,
        ..FakeData::default()
    }
}

fn production_config(
    session: &Arc<CommitGraphSession>,
    token_store: Arc<dyn TokenStore>,
    api_factory: Option<PrApiFactory>,
) -> PrConfig {
    let mut config = PrConfig::production(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        token_store,
        "github.com".to_string(),
        "octocat".to_string(),
    );
    config.options = PrOptions {
        auto_refresh: Duration::ZERO,
        ..PrOptions::default()
    };
    config.api_factory = api_factory;
    config
}

// ---------------------------------------------------------------------------
// 数据层：列表过滤 / 分支匹配 / 详情 / checks / diff / keychain 重试
// ---------------------------------------------------------------------------

#[test]
fn production_hub_loads_list_filters_branch_detail_checks_and_diff() {
    let repo = TestRepo::new("production");
    repo.add_remote("origin", "https://github.com/ShiningRay/bosk.git");
    repo.checkout_new_branch("feature/x");
    let session = repo.session();
    let token_store = Arc::new(MemoryTokenStore::new());
    let token = SecretToken::new("ghp_test_secret_token_123");
    save_host_token(token_store.as_ref(), &GitHubHost::github_com(), &token).unwrap();

    let fake = FakePrApi::new(base_fake_data());
    let fake_for_factory = Arc::clone(&fake);
    let seen_token = Arc::new(Mutex::new(None::<String>));
    let seen_token_factory = Arc::clone(&seen_token);
    let factory: PrApiFactory = Arc::new(move |host, token| {
        assert_eq!(host.name, "github.com");
        *seen_token_factory.lock().unwrap() = Some(token.expose().to_string());
        Ok(Arc::clone(&fake_for_factory) as Arc<dyn PrApi>)
    });
    let hub = PrHub::new_production(production_config(
        &session,
        token_store.clone() as Arc<dyn TokenStore>,
        Some(factory),
    ));

    wait_until(
        "hub ready + list + branch loaded",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            matches!(snap.phase, PrPhase::Ready { .. })
                && !snap.list_loading
                && !snap.branch_loading
                && !snap.initializing
        },
    );
    let snap = hub.snapshot();
    match &snap.phase {
        PrPhase::Ready {
            host,
            full_name,
            remote_name,
        } => {
            assert_eq!(host, "github.com");
            assert_eq!(full_name, "ShiningRay/bosk");
            assert_eq!(remote_name, "origin");
        }
        other => panic!("expected Ready, got {other:?}"),
    }
    assert_eq!(snap.login, "octocat");
    assert_eq!(snap.current_branch.as_deref(), Some("feature/x"));
    assert_eq!(
        *seen_token.lock().unwrap(),
        Some("ghp_test_secret_token_123".to_string()),
        "token must come from the OS keychain store"
    );

    // 列表：open 包含 draft（状态图标区分）。
    let numbers: Vec<u64> = snap.list.iter().map(|pr| pr.number).collect();
    assert_eq!(numbers, vec![1, 2, 66]);
    let first = &snap.list[0];
    assert_eq!(first.title, "Open PR");
    assert_eq!(first.user.as_ref().unwrap().login, "alice");
    assert_eq!(first.comments, 5);
    assert_eq!(first.updated_at.as_deref(), Some("2027-01-02T04:05:06Z"));
    assert!(snap.list[1].draft);
    // 分支 ↔ PR：feature/x 只匹配同仓 PR #1；fork PR #66（head repo
    // contributor/bosk）不属于当前 base 仓库身份，不得误匹配。
    let branch_prs = snap.branch_prs_for("feature/x");
    assert_eq!(
        branch_prs.iter().map(|pr| pr.number).collect::<Vec<_>>(),
        vec![1],
        "base repo workspace must not match fork head repo"
    );
    assert_eq!(
        snap.primary_pr_for_branch("feature/x").map(|pr| pr.number),
        Some(1)
    );

    // 过滤切换：draft / merged / closed。
    hub.set_filter(PrFilter::Draft);
    wait_until("draft list", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.list_filter == PrFilter::Draft && !snap.list_loading
    });
    assert_eq!(
        hub.snapshot()
            .list
            .iter()
            .map(|pr| pr.number)
            .collect::<Vec<_>>(),
        vec![2]
    );
    hub.set_filter(PrFilter::Merged);
    wait_until("merged list", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.list_filter == PrFilter::Merged && !snap.list_loading
    });
    assert_eq!(hub.snapshot().list[0].number, 3);
    assert!(hub.snapshot().list[0].is_merged());
    hub.set_filter(PrFilter::Closed);
    wait_until("closed list", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.list_filter == PrFilter::Closed && !snap.list_loading
    });
    assert_eq!(hub.snapshot().list[0].number, 4);
    let calls = fake.calls();
    assert!(calls.contains(&"list:open".to_string()));
    assert!(calls.contains(&"list:draft".to_string()));
    assert!(calls.contains(&"list:merged".to_string()));
    assert!(calls.contains(&"list:closed".to_string()));

    // 选中 PR #66：详情 + checks + diff 后台加载。
    hub.select_pr(66);
    wait_until(
        "detail + checks + diff loaded",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            snap.selected == Some(66)
                && !snap.detail_loading
                && !snap.checks_loading
                && !snap.diff_loading
                && snap.detail.is_some()
                && snap.checks.is_some()
                && snap.diff.is_some()
        },
    );
    let snap = hub.snapshot();
    let detail = snap.detail.as_ref().unwrap();
    assert_eq!(detail.pull.number, 66);
    assert_eq!(detail.assignees[0].login, "assignee-carol");
    assert_eq!(detail.requested_reviewers[0].login, "reviewer-bob");
    assert_eq!(detail.milestone.as_ref().unwrap().title, "v1.0");
    assert_eq!(detail.mergeable, Some(true));
    assert_eq!(
        detail
            .pull
            .head
            .as_ref()
            .unwrap()
            .repo
            .as_ref()
            .unwrap()
            .full_name,
        "contributor/bosk"
    );
    let checks = snap.checks.as_ref().unwrap();
    assert_eq!(checks.state, CheckState::Failure);
    assert_eq!(
        (checks.total, checks.passed, checks.pending, checks.failing),
        (3, 1, 1, 1)
    );
    assert_eq!(check_state_color_u32(CheckState::Failure), 0xcf222e);
    let diff = snap.diff.as_ref().unwrap();
    assert_eq!(diff.files.len(), 3);
    let parsed = diff
        .parsed
        .as_ref()
        .expect("PR diff parsed through diff-core/ui-diff");
    assert_eq!(parsed.file_count(), 2);
    assert!(!diff.patch_truncated);
    assert_eq!(
        diff.skipped_files, 1,
        "binary file without patch is skipped"
    );
    assert!(
        diff.notice
            .as_deref()
            .unwrap_or("")
            .contains("没有文本 patch")
    );
    let calls = fake.calls();
    assert!(calls.contains(&"detail:66".to_string()));
    assert!(calls.contains(&"checks:headsha66".to_string()));
    assert!(calls.contains(&"files:66".to_string()));
    // 只读约束：调用日志只有读操作前缀。
    for call in &calls {
        assert!(
            call.starts_with("list:")
                || call.starts_with("branch:")
                || call.starts_with("detail:")
                || call.starts_with("checks:")
                || call.starts_with("files:"),
            "unexpected call {call}"
        );
    }
    // 手动刷新（rate-limited / 限频手动入口）：重新拉取已选 PR 及列表。
    let before = fake.calls().len();
    hub.refresh_all();
    wait_until("manual refresh completed", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading
            && !snap.branch_loading
            && !snap.detail_loading
            && !snap.checks_loading
            && !snap.diff_loading
    });
    assert!(
        fake.calls().len() > before,
        "manual refresh must re-query API"
    );
    // token 不进入 Debug / 错误文本。
    let dbg = format!("{hub:?}");
    assert!(!dbg.contains("ghp_test_secret_token_123"), "{dbg}");
}

#[test]
fn fork_workspace_matches_fork_pr_and_diff_degrades_over_cap() {
    let repo = TestRepo::new("fork-workspace");
    repo.add_remote("origin", "https://github.com/contributor/bosk.git");
    repo.add_remote("upstream", "https://github.com/ShiningRay/bosk.git");
    repo.checkout_new_branch("feature/fork");
    let session = repo.session();
    let fake = FakePrApi::new(base_fake_data());
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".to_string(),
            repo: "bosk".to_string(),
        },
        vec![
            "contributor/bosk".to_string(),
            "ShiningRay/bosk".to_string(),
        ],
        "upstream",
        PrOptions {
            auto_refresh: Duration::ZERO,
            max_patch_bytes: 100,
            files_max_pages: 5,
            ..PrOptions::default()
        },
    );
    wait_until("fork branch loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && !snap.branch_loading && snap.current_branch.is_some()
    });
    let snap = hub.snapshot();
    assert!(matches!(&snap.phase, PrPhase::Ready { remote_name, .. } if remote_name == "upstream"));
    let branch_prs = snap.branch_prs_for("feature/fork");
    assert_eq!(
        branch_prs.iter().map(|pr| pr.number).collect::<Vec<_>>(),
        vec![66],
        "fork PR matches local fork workspace via head repo full_name"
    );
    assert_eq!(
        branch_prs[0]
            .head
            .as_ref()
            .unwrap()
            .repo
            .as_ref()
            .unwrap()
            .full_name,
        "contributor/bosk"
    );
    assert_eq!(
        branch_prs[0]
            .base
            .as_ref()
            .unwrap()
            .repo
            .as_ref()
            .unwrap()
            .full_name,
        "ShiningRay/bosk"
    );

    hub.select_pr(66);
    wait_until("fork pr loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.detail.is_some() && snap.diff.is_some() && !snap.diff_loading
    });
    let snap = hub.snapshot();
    let detail = snap.detail.as_ref().unwrap();
    assert_eq!(detail.pull.head.as_ref().unwrap().ref_name, "feature/fork");
    let diff = snap.diff.as_ref().unwrap();
    assert!(
        diff.patch_truncated,
        "100-byte cap must degrade large PR patch"
    );
    assert_eq!(diff.files.len(), 3, "file list is preserved for degrade");
    assert_eq!(diff.included_files, 0);
    assert!(diff.notice.as_deref().unwrap_or("").contains("已降级"));
}

#[test]
fn no_github_remote_not_connected_and_rate_limit_are_reported_gracefully() {
    // 无 GitHub remote。
    let repo = TestRepo::new("no-remote");
    let session = repo.session();
    let store = Arc::new(MemoryTokenStore::new());
    let hub = PrHub::new_production(PrConfig::production(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        store.clone() as Arc<dyn TokenStore>,
        "github.com".to_string(),
        String::new(),
    ));
    wait_until("no remote phase", Duration::from_secs(10), || {
        matches!(hub.snapshot().phase, PrPhase::NoGithubRemote { .. })
    });
    let phase = hub.snapshot().phase;
    match phase {
        PrPhase::NoGithubRemote { detail } => {
            assert!(detail.contains("没有配置 git remote"), "{detail}");
        }
        other => panic!("expected NoGithubRemote, got {other:?}"),
    }

    // 有 GitHub remote 但 keychain 未连接。
    let connected_repo = TestRepo::new("not-connected");
    connected_repo.add_remote("origin", "https://github.com/ShiningRay/bosk.git");
    let connected_session = connected_repo.session();
    let store = Arc::new(MemoryTokenStore::new());
    let fake = FakePrApi::new(base_fake_data());
    let fake_factory = Arc::clone(&fake);
    let factory: PrApiFactory =
        Arc::new(move |_host, _token| Ok(Arc::clone(&fake_factory) as Arc<dyn PrApi>));
    let hub = PrHub::new_production(production_config(
        &connected_session,
        store.clone() as Arc<dyn TokenStore>,
        Some(factory),
    ));
    wait_until("not connected phase", Duration::from_secs(10), || {
        matches!(hub.snapshot().phase, PrPhase::NotConnected { .. })
    });
    match hub.snapshot().phase {
        PrPhase::NotConnected { host } => assert_eq!(host, "github.com"),
        other => panic!("expected NotConnected, got {other:?}"),
    }

    // 保存 token 后重试（Preferences 连接账号后手动刷新）。
    save_host_token(
        store.as_ref(),
        &GitHubHost::github_com(),
        &SecretToken::new("ghp_retry_token"),
    )
    .unwrap();
    hub.refresh_all();
    wait_until("retry init ready", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        matches!(snap.phase, PrPhase::Ready { .. }) && !snap.list_loading && !snap.initializing
    });
    assert!(matches!(hub.snapshot().phase, PrPhase::Ready { .. }));

    // rate limit：记录错误 + 退避时间，自动刷新被抑制。
    let mut data = base_fake_data();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    data.list_error = Some(GitHubError::RateLimited {
        reset_at: Some(now + 120),
    });
    let fake = FakePrApi::new(data);
    let session = repo.session();
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".to_string(),
            repo: "bosk".to_string(),
        },
        vec!["ShiningRay/bosk".to_string()],
        "origin",
        PrOptions {
            auto_refresh: Duration::from_millis(1),
            ..PrOptions::default()
        },
    );
    wait_until("rate limit recorded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && snap.list_error.is_some()
    });
    let snap = hub.snapshot();
    let error = snap.list_error.as_deref().unwrap();
    assert!(error.contains("速率限制"), "{error}");
    assert!(
        !error.contains("ghp_"),
        "token must never appear in errors: {error}"
    );
    assert!(snap.rate_limited_until.is_some());
    assert!(
        !hub.maybe_auto_refresh(),
        "auto refresh must back off on rate limit"
    );
}

// ---------------------------------------------------------------------------
// GPUI：PR 面板（列表过滤 / 刷新 / 详情 / checks / diff / Split-Unified）
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn pr_panel_renders_list_detail_checks_and_diff_controls(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("panel");
    repo.add_remote("origin", "https://github.com/contributor/bosk.git");
    repo.add_remote("upstream", "https://github.com/ShiningRay/bosk.git");
    repo.checkout_new_branch("feature/fork");
    let session = repo.session();
    let fake = FakePrApi::new(base_fake_data());
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".to_string(),
            repo: "bosk".to_string(),
        },
        vec![
            "contributor/bosk".to_string(),
            "ShiningRay/bosk".to_string(),
        ],
        "upstream",
        PrOptions {
            auto_refresh: Duration::ZERO,
            ..PrOptions::default()
        },
    );
    session.attach_pr_hub(Arc::clone(&hub));
    wait_until("hub loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && !snap.branch_loading && !snap.initializing
    });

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
                .find(ElementId::Name(SharedString::from("pr-filter-open")))
                .visible(),
            "filter tabs visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-refresh")))
                .visible(),
            "refresh button visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-row-66")))
                .visible(),
            "PR row #66 rendered in virtual list"
        );
    })
    .expect("find PR panel controls");

    // 过滤按钮点击：Draft → 只显示 draft PR；再切回 Open。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-filter-draft")), cx);
    })
    .expect("click draft filter");
    wait_until("draft filter applied", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.list_filter == PrFilter::Draft && !snap.list_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    cx.read(|cx| {
        assert_eq!(
            panel
                .read(cx)
                .list()
                .unwrap()
                .iter()
                .map(|pr| pr.number)
                .collect::<Vec<_>>(),
            vec![2]
        );
    });
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-filter-open")), cx);
    })
    .expect("click open filter");
    wait_until("open filter applied", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.list_filter == PrFilter::Open && !snap.list_loading
    });

    // 选中 PR #66 → 详情 + checks + diff 就绪。
    cx.update_entity(&panel, |panel, cx| panel.select_pr(66, cx));
    wait_until("pr 66 detail/checks/diff", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(66)
            && snap.detail.is_some()
            && snap.checks.is_some()
            && snap.diff.is_some()
            && !snap.detail_loading
            && !snap.checks_loading
            && !snap.diff_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render PR detail");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-open-browser")))
                .visible(),
            "open-in-browser button visible for selected PR"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-check-0")))
                .visible(),
            "checks entry clickable (opens web URL)"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-diff-mode-toggle")))
                .visible(),
            "Split/Unified toggle visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-diff-expand")))
                .visible(),
            "expand context button visible"
        );
    })
    .expect("find detail/checks/diff controls");
    cx.read(|cx| {
        let panel = panel.read(cx);
        let detail = panel.detail().expect("detail");
        assert_eq!(detail.pull.title, "Fork PR for feature branch");
        assert_eq!(detail.pull.comments, 2);
        assert_eq!(detail.assignees[0].login, "assignee-carol");
        assert_eq!(
            panel.browser_url().as_deref(),
            Some("https://github.com/ShiningRay/bosk/pull/66")
        );
        let checks = panel.checks().expect("checks");
        assert_eq!(
            (checks.total, checks.passed, checks.pending, checks.failing),
            (3, 1, 1, 1)
        );
        let diff = panel.diff_data().expect("diff");
        assert_eq!(diff.files.len(), 3);
        assert_eq!(diff.parsed.as_ref().unwrap().file_count(), 2);
        assert_eq!(panel.app_diff().expect("app diff").mode_label(), "Split");
    });

    // Split → Unified 真实点击按钮。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("pr-diff-mode-toggle")),
            cx,
        );
    })
    .expect("click mode toggle");
    cx.read(|cx| {
        assert_eq!(panel.read(cx).app_diff().unwrap().mode_label(), "Unified");
    });
    // 展开 / 折叠上下文按钮可点击（复用 diff_view AppDiff）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-diff-expand")), cx);
        window.click(ElementId::Name(SharedString::from("pr-diff-collapse")), cx);
    })
    .expect("click expand/collapse");

    // 手动刷新：重新请求 API。
    let before = fake.calls().len();
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-refresh")), cx);
    })
    .expect("click refresh");
    wait_until("refresh requery", Duration::from_secs(10), || {
        fake.calls().len() > before
    });
    wait_until("refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading
            && !snap.branch_loading
            && !snap.detail_loading
            && !snap.checks_loading
            && !snap.diff_loading
    });
}

// ---------------------------------------------------------------------------
// GPUI：未连接 keychain 提示 Preferences 连接 + 保存 token 后重试
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn pr_panel_not_connected_prompts_preferences_and_recovers_after_connect(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("not-connected-panel");
    repo.add_remote("origin", "https://github.com/ShiningRay/bosk.git");
    let session = repo.session();
    let store = Arc::new(MemoryTokenStore::new());
    let fake = FakePrApi::new(base_fake_data());
    let fake_factory = Arc::clone(&fake);
    let seen_token = Arc::new(Mutex::new(None::<String>));
    let seen_token_factory = Arc::clone(&seen_token);
    let factory: PrApiFactory = Arc::new(move |_host, token| {
        *seen_token_factory.lock().unwrap() = Some(token.expose().to_string());
        Ok(Arc::clone(&fake_factory) as Arc<dyn PrApi>)
    });
    let hub = PrHub::new_production(production_config(
        &session,
        store.clone() as Arc<dyn TokenStore>,
        Some(factory),
    ));
    wait_until("not connected", Duration::from_secs(10), || {
        matches!(hub.snapshot().phase, PrPhase::NotConnected { .. })
    });

    let mut window_handle = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        window_handle = Some(window.window_handle());
        PullRequestPanel::with_hub(window, cx, Arc::clone(&hub), None)
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    cx.read(|cx| {
        let status = panel.read(cx).status().to_string();
        assert!(status.contains("未连接 GitHub 账号"), "{status}");
        assert!(status.contains("github.com"), "{status}");
    });
    let handle = window_handle.expect("window handle");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render not-connected PR panel");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-open-preferences")))
                .visible(),
            "Preferences connect hint button visible"
        );
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-refresh")))
                .visible(),
            "retry/refresh button visible"
        );
    })
    .expect("find not-connected controls");

    // 模拟 Preferences → Accounts 连接成功（token 写入同一 keychain store），
    // 点击刷新：重新检测并加载列表。
    save_host_token(
        store.as_ref(),
        &GitHubHost::github_com(),
        &SecretToken::new("ghp_after_connect"),
    )
    .unwrap();
    cx.update_entity(&panel, |panel, cx| {
        panel.refresh_from_settings(cx);
    });
    wait_until("ready after connect", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        matches!(snap.phase, PrPhase::Ready { .. })
            && !snap.list_loading
            && !snap.branch_loading
            && !snap.initializing
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render ready PR panel");
    assert_eq!(
        *seen_token.lock().unwrap(),
        Some("ghp_after_connect".to_string())
    );
    cx.read(|cx| {
        let panel = panel.read(cx);
        let status = panel.status().to_string();
        assert!(status.contains("ShiningRay/bosk"), "{status}");
        assert!(
            !status.contains("ghp_after_connect"),
            "token must never appear in status: {status}"
        );
        assert_eq!(panel.list().unwrap().len(), 3);
    });
}

// ---------------------------------------------------------------------------
// GPUI：侧栏分支行 PR 徽标 + Commit Graph 状态栏徽标
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_branch_badge_and_commit_graph_header_badge_select_pr(cx: &mut TestAppContext) {
    init_app(cx);
    let repo = TestRepo::new("badges");
    repo.add_remote("origin", "https://github.com/contributor/bosk.git");
    repo.add_remote("upstream", "https://github.com/ShiningRay/bosk.git");
    repo.checkout_new_branch("feature/fork");
    let session = repo.session();
    let fake = FakePrApi::new(base_fake_data());
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".to_string(),
            repo: "bosk".to_string(),
        },
        vec![
            "contributor/bosk".to_string(),
            "ShiningRay/bosk".to_string(),
        ],
        "upstream",
        PrOptions {
            auto_refresh: Duration::ZERO,
            ..PrOptions::default()
        },
    );
    session.attach_pr_hub(Arc::clone(&hub));
    wait_until("branch pr loaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.branch_loading && !snap.list_loading
    });

    // 侧栏：分支行 #66 徽标可点击选中 PR。
    let mut sidebar_handle = None;
    let (sidebar, cx) = cx.add_window_view(|window, cx| {
        sidebar_handle = Some(window.window_handle());
        SidebarPanel::with_session(window, cx, Arc::clone(&session))
    });
    wait_until("sidebar refs loaded", Duration::from_secs(10), || {
        let snap = session.refs_snapshot();
        !snap.loading && snap.refs.is_some()
    });
    cx.update_entity(&sidebar, |panel, cx| {
        panel.sidebar_view_mut().unwrap().poll_refs(cx);
    });
    cx.read(|cx| {
        let view = sidebar.read(cx).sidebar_view().unwrap();
        let prs = view.branch_prs();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 66);
        assert!(view.status().to_string().contains("分支 PR #66"));
    });
    let handle = sidebar_handle.expect("sidebar window");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render sidebar");
    let badge_id = ElementId::Name(SharedString::from("pr-badge-sidebar-feature/fork-66"));
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window.find(badge_id.clone()).visible(),
            "sidebar PR badge visible"
        );
    })
    .expect("find sidebar PR badge");
    cx.update_window(handle, |_root, window, cx| {
        window.click(badge_id.clone(), cx);
    })
    .expect("click sidebar PR badge");
    wait_until("badge click selected pr", Duration::from_secs(10), || {
        hub.snapshot().selected == Some(66)
    });

    // Commit Graph：状态栏/头部 PR 徽标可见且可点击选中。
    session
        .ensure_stream_started()
        .expect("start commit stream");
    wait_until(
        "commit graph stream loaded",
        Duration::from_secs(10),
        || session.session().commit_snapshot().is_complete(),
    );
    let mut graph_handle = None;
    let (graph, cx) = cx.add_window_view(|window, cx| {
        graph_handle = Some(window.window_handle());
        CommitListPanel::with_session(window, cx, Arc::clone(&session))
    });
    cx.update_entity(&graph, |panel, cx| {
        let view = panel.graph_view_mut().unwrap();
        view.refresh(cx);
        view.poll_pr(cx);
    });
    let handle = graph_handle.expect("graph window");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render commit graph");
    let header_badge = ElementId::Name(SharedString::from("pr-badge-header-66"));
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window.find(header_badge.clone()).visible(),
            "commit graph header PR badge visible"
        );
    })
    .expect("find commit graph PR badge");
    // 先切到别的 PR 再点徽标，验证点击确实触发选中 #66。
    cx.update_entity(&graph, |_panel, cx| {
        hub.select_pr(1);
        // 让 Hub 立即处于其他选中态，再点击徽标。
        cx.notify();
    });
    wait_until("hub selected 1", Duration::from_secs(10), || {
        hub.snapshot().selected == Some(1)
    });
    cx.update_window(handle, |_root, window, cx| {
        window.click(header_badge.clone(), cx);
    })
    .expect("click commit graph PR badge");
    wait_until(
        "header badge click selected 66",
        Duration::from_secs(10),
        || hub.snapshot().selected == Some(66),
    );
}

// ---------------------------------------------------------------------------
// Workbench 接线：每标签一个 PR Hub + 默认布局含 PR 面板
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn workbench_creates_pr_hub_per_tab_and_handles_no_remote(cx: &mut TestAppContext) {
    init_app(cx);
    let repo_a = TestRepo::new("wb-a");
    let repo_b = TestRepo::new("wb-b");
    let state_dir = std::env::temp_dir().join(format!(
        "bosk-github-pr-wb-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let store = SettingsStore::new(&state_dir, None);
    cx.update(|cx| {
        cx.set_global(SettingsGlobal { store });
    });
    let layout_store = LayoutStore::new(&state_dir);
    let (view, cx) = cx.add_window_view(|window, cx| {
        ui_workbench::WorkbenchView::new(
            layout_store,
            vec![repo_a.path.clone(), repo_b.path.clone()],
            None,
            window,
            cx,
        )
    });
    // 每标签独立 PR Hub。
    cx.read(|cx| {
        let view = view.read(cx);
        let hub_a = view.pr_hub_at(0).expect("tab a PR hub");
        let hub_b = view.pr_hub_at(1).expect("tab b PR hub");
        assert_eq!(hub_a.repo_path(), repo_a.path.as_path());
        assert_eq!(hub_b.repo_path(), repo_b.path.as_path());
        assert!(!Arc::ptr_eq(&hub_a, &hub_b));
    });
    // 两个标签都没有 GitHub remote → 各自 NoGithubRemote（不触碰真实 keychain）。
    wait_until("hub a settled", Duration::from_secs(10), || {
        let phase = cx.read(|cx| view.read(cx).pr_hub_at(0).unwrap().snapshot().phase);
        !matches!(phase, PrPhase::Initializing)
    });
    let phase_a = cx.read(|cx| view.read(cx).pr_hub_at(0).unwrap().snapshot().phase);
    assert!(
        matches!(phase_a, PrPhase::NoGithubRemote { .. }),
        "{phase_a:?}"
    );
    wait_until("hub b settled", Duration::from_secs(10), || {
        let phase = cx.read(|cx| view.read(cx).pr_hub_at(1).unwrap().snapshot().phase);
        !matches!(phase, PrPhase::Initializing)
    });
    let phase_b = cx.read(|cx| view.read(cx).pr_hub_at(1).unwrap().snapshot().phase);
    assert!(
        matches!(phase_b, PrPhase::NoGithubRemote { .. }),
        "{phase_b:?}"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[gpui_kit::test]
fn pr_panel_activation_selects_pr_tab_in_default_dock_layout(cx: &mut TestAppContext) {
    init_app(cx);
    cx.update(|cx| {
        let _ = gpui_kit::base::Theme::global_mut(cx);
        register_workbench_panels(cx);
    });
    let (area, cx) = cx.add_window_view(|window, cx| {
        let skin = DockSkin::new(cx);
        let mut area = DockArea::new("pr-activate", Some(STATE_VERSION as usize), window, cx)
            .with_renderer(skin);
        install_default_layout(&mut area, window, cx);
        area
    });
    let area_id = area.entity_id();
    let dumped = cx.update_entity(&area, |area, cx| area.dump(cx));
    assert_eq!(
        dumped.center.children[0].info.active_index(),
        Some(0),
        "Commit Graph is the default active center tab"
    );
    assert!(
        cx.read(|cx| PrPanelRegistry::lookup(cx, area_id).is_some()),
        "PR panel entity registered for dock area"
    );
    // 徽标点击入口：把中心区切到 PR 面板标签（index 1）。
    let weak = area.downgrade();
    cx.update(|window, cx| {
        activate_pr_panel(Some(&weak), window, cx);
    });
    let dumped = cx.update_entity(&area, |area, cx| area.dump(cx));
    assert_eq!(
        dumped.center.children[0].info.active_index(),
        Some(1),
        "activate_pr_panel switches the center dock to the GitHub PR tab"
    );
}

#[test]
fn auto_refresh_is_rate_limited_and_manual_refresh_is_not() {
    let repo = TestRepo::new("auto-refresh");
    let session = repo.session();
    let fake = FakePrApi::new(base_fake_data());
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".to_string(),
            repo: "bosk".to_string(),
        },
        vec!["ShiningRay/bosk".to_string()],
        "origin",
        PrOptions {
            auto_refresh: Duration::from_millis(150),
            ..PrOptions::default()
        },
    );
    wait_until("initial load", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && !snap.branch_loading && !snap.initializing
    });
    let calls_before = fake.calls().len();
    assert!(
        !hub.maybe_auto_refresh(),
        "auto refresh not due immediately"
    );
    std::thread::sleep(Duration::from_millis(180));
    assert!(hub.maybe_auto_refresh(), "auto refresh due after interval");
    wait_until("auto refresh requery", Duration::from_secs(10), || {
        fake.calls().len() > calls_before
    });
    wait_until("auto refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && !snap.branch_loading
    });
    assert!(
        !hub.maybe_auto_refresh(),
        "auto refresh is rate limited again"
    );
    // 手动刷新不受自动刷新间隔限制。
    let calls_before = fake.calls().len();
    hub.refresh_all();
    wait_until("manual refresh requery", Duration::from_secs(10), || {
        fake.calls().len() > calls_before
    });
}
