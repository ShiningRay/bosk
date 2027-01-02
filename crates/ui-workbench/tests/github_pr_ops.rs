//! PR 操作（issue #67）集成测试：
//! - 真实 git 临时仓库 + 裸远端：fetch refspec、本地分支 checkout、worktree
//!   打开/更新、同名分支/worktree 冲突、fork PR 同 refspec；
//! - fake PrApi（记录请求 + 错误注入）+ PrHub：创建 PR / 评论 / 审核 /
//!   行内评论 + suggestion / 元数据 / 合并三策略 + 删分支 / 关闭 / 错误分类；
//! - GPUI 面板：动作按钮 / 对话框显式确认（未确认不写）/ 校验失败保留对话框 /
//!   合并影响展示 / 成功后刷新 / checkout + worktree 结果展示 / workbench 打开
//!   worktree 标签。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use github::{
    BranchRef, CheckRun, CheckStatus, CreatePullRequest, CreateReviewRequest, GitHubError,
    GitHubHost, InlineCommentRequest, IssueComment, Label, MergeMethod, MergePullRequest,
    MergeResult, PrErrorKind, PrFilter, PullRequest, PullRequestDetail, PullRequestFile,
    PullRequestFiles, RepositoryRef, ReviewComment, ReviewEvent, ReviewResponse,
    UpdatePullRequestMetadata, User,
};
use gpui_kit::AppContext as _;
use gpui_kit::ElementId;
use gpui_kit::SharedString;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;
use ui_workbench::github_pr::{
    GitHubRemote, PrActionKind, PrActionReport, PrApi, PrHub, PrOptions, PrPhase,
};
use ui_workbench::pr_ops::{
    PrCheckoutError, PrCheckoutOptions, default_pr_worktree_path, perform_pr_checkout,
    plan_pr_fetch_args, pr_fetch_refspec, pr_local_branch, pr_tracking_ref,
};
use ui_workbench::pr_panel::PullRequestPanel;

// ---------------------------------------------------------------------------
// git 夹具：bare 远端 + consumer 仓库
// ---------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_allow_fail(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

struct GitFixture {
    root: PathBuf,
    bare: PathBuf,
    consumer: PathBuf,
}

impl GitFixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "bosk-pr-ops-it-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bare = root.join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "--initial-branch=main"]);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-b", "main"]);
        git(&seed, &["config", "user.email", "test@bosk.local"]);
        git(&seed, &["config", "user.name", "Bosk Test"]);
        std::fs::write(seed.join("README.md"), "# base\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "base commit"]);
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&seed, &["push", "-q", "-u", "origin", "main"]);
        let consumer = root.join("consumer");
        git(
            &root,
            &[
                "clone",
                "-q",
                bare.to_str().unwrap(),
                consumer.to_str().unwrap(),
            ],
        );
        git(&consumer, &["config", "user.email", "test@bosk.local"]);
        git(&consumer, &["config", "user.name", "Bosk Test"]);
        git(&consumer, &["config", "core.autocrlf", "false"]);
        Self {
            root,
            bare,
            consumer,
        }
    }

    /// 推送/更新 `refs/pull/<number>/head`（fork PR 同样落在 base 远端此 ref）。
    fn push_pr_commit(&self, number: u64, file: &str, content: &str) -> String {
        let src = self.root.join(format!("pr-src-{number}"));
        if !src.exists() {
            git(
                &self.root,
                &[
                    "clone",
                    "-q",
                    self.bare.to_str().unwrap(),
                    src.to_str().unwrap(),
                ],
            );
            git(&src, &["config", "user.email", "test@bosk.local"]);
            git(&src, &["config", "user.name", "Bosk Test"]);
            git(&src, &["checkout", "-q", "-b", &format!("pr-src-{number}")]);
        }
        std::fs::write(src.join(file), content).unwrap();
        git(&src, &["add", "."]);
        git(
            &src,
            &["commit", "-q", "-m", &format!("pr #{number} {file}")],
        );
        git(
            &src,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/pull/{number}/head"),
            ],
        );
        git(&src, &["rev-parse", "HEAD"])
    }

    fn session(&self) -> Arc<ui_workbench::commit_graph::CommitGraphSession> {
        Arc::new(ui_workbench::commit_graph::CommitGraphSession::open(&self.consumer).unwrap())
    }
}

impl Drop for GitFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait_until(what: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        assert!(start.elapsed() < timeout, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// checkout / worktree（真实 git）
// ---------------------------------------------------------------------------

#[test]
fn checkout_branch_fetch_refspec_and_update_again() {
    let fixture = GitFixture::new("checkout");
    let first_sha = fixture.push_pr_commit(42, "feature.txt", "first\n");
    assert_eq!(
        pr_fetch_refspec("origin", 42),
        "refs/pull/42/head:refs/remotes/origin/pr/42"
    );
    assert_eq!(pr_local_branch(42), "pr-42");
    assert_eq!(pr_tracking_ref("origin", 42), "refs/remotes/origin/pr/42");
    assert!(
        plan_pr_fetch_args("origin", 42)
            .contains(&"refs/pull/42/head:refs/remotes/origin/pr/42".to_string())
    );

    let outcome = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        42,
        &PrCheckoutOptions::branch(),
    )
    .expect("checkout PR branch");
    assert_eq!(outcome.branch, "pr-42");
    assert_eq!(outcome.worktree_path, None);
    assert!(!outcome.updated_existing);
    assert_eq!(outcome.head_sha.as_deref(), Some(first_sha.as_str()));
    assert_eq!(
        git(&fixture.consumer, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "pr-42"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.consumer.join("feature.txt")).unwrap(),
        "first\n"
    );
    assert_eq!(
        git(
            &fixture.consumer,
            &["rev-parse", "refs/remotes/origin/pr/42"]
        ),
        first_sha
    );

    // 再次 fetch + 快进更新本地分支。
    let second_sha = fixture.push_pr_commit(42, "feature.txt", "second\n");
    let outcome = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        42,
        &PrCheckoutOptions::branch(),
    )
    .expect("update PR branch");
    assert!(outcome.updated_existing);
    assert_eq!(outcome.head_sha.as_deref(), Some(second_sha.as_str()));
    assert_eq!(
        std::fs::read_to_string(fixture.consumer.join("feature.txt")).unwrap(),
        "second\n"
    );
}

#[test]
fn worktree_checkout_does_not_touch_current_worktree_and_updates() {
    let fixture = GitFixture::new("worktree");
    let first_sha = fixture.push_pr_commit(43, "wt.txt", "wt v1\n");
    let wt_path = fixture.root.join("consumer-pr-43");
    let outcome = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        43,
        &PrCheckoutOptions::worktree(wt_path.clone()),
    )
    .expect("open PR in worktree");
    assert_eq!(outcome.worktree_path.as_deref(), Some(wt_path.as_path()));
    assert!(!outcome.updated_existing);
    assert_eq!(outcome.head_sha.as_deref(), Some(first_sha.as_str()));
    // 当前工作区保持 main，不被污染。
    assert_eq!(
        git(&fixture.consumer, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert!(!fixture.consumer.join("wt.txt").exists());
    assert_eq!(
        std::fs::read_to_string(wt_path.join("wt.txt")).unwrap(),
        "wt v1\n"
    );
    assert_eq!(
        git(&wt_path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "pr-43"
    );
    assert_eq!(
        default_pr_worktree_path(&fixture.consumer, 43)
            .file_name()
            .unwrap()
            .to_string_lossy(),
        "consumer-pr-43"
    );

    // 再次打开：快进更新已有 worktree。
    let second_sha = fixture.push_pr_commit(43, "wt.txt", "wt v2\n");
    let outcome = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        43,
        &PrCheckoutOptions::worktree(wt_path.clone()),
    )
    .expect("update existing worktree");
    assert!(outcome.updated_existing);
    assert_eq!(outcome.head_sha.as_deref(), Some(second_sha.as_str()));
    assert_eq!(
        std::fs::read_to_string(wt_path.join("wt.txt")).unwrap(),
        "wt v2\n"
    );
}

#[test]
fn checkout_conflicts_are_reported_without_overwriting_local_state() {
    let fixture = GitFixture::new("conflicts");

    // 1) 本地分支 pr-44 有未合入提交：与 PR head 分歧 -> 拒绝覆盖。
    git(&fixture.consumer, &["checkout", "-q", "-b", "pr-44"]);
    std::fs::write(fixture.consumer.join("local.txt"), "local work\n").unwrap();
    git(&fixture.consumer, &["add", "."]);
    git(&fixture.consumer, &["commit", "-q", "-m", "local commit"]);
    let local_sha = git(&fixture.consumer, &["rev-parse", "pr-44"]);
    git(&fixture.consumer, &["checkout", "-q", "main"]);
    fixture.push_pr_commit(44, "pr.txt", "remote work\n");
    let err = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        44,
        &PrCheckoutOptions::branch(),
    )
    .expect_err("diverged branch must conflict");
    assert!(
        matches!(err, PrCheckoutError::BranchConflict { .. }),
        "{err}"
    );
    assert!(err.is_conflict());
    assert!(err.to_string().contains("pr-44"));
    assert_eq!(git(&fixture.consumer, &["rev-parse", "pr-44"]), local_sha);

    // 2) worktree 目标路径已存在且不是 git worktree -> WorktreeConflict。
    let occupied = fixture.root.join("occupied");
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("keep.txt"), "do not delete\n").unwrap();
    fixture.push_pr_commit(45, "pr45.txt", "pr45\n");
    let err = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        45,
        &PrCheckoutOptions::worktree(occupied.clone()),
    )
    .expect_err("occupied path must conflict");
    assert!(
        matches!(err, PrCheckoutError::WorktreeConflict { .. }),
        "{err}"
    );
    assert!(occupied.join("keep.txt").exists());

    // 3) 分支已被另一个 worktree 检出：分支模式冲突；worktree 同路径更新 OK。
    let wt_ok = fixture.root.join("consumer-pr-45");
    perform_pr_checkout(
        &fixture.consumer,
        "origin",
        45,
        &PrCheckoutOptions::worktree(wt_ok.clone()),
    )
    .expect("worktree add");
    let err = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        45,
        &PrCheckoutOptions::branch(),
    )
    .expect_err("branch checked out elsewhere");
    assert!(
        matches!(err, PrCheckoutError::WorktreeConflict { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("pr-45"));
    let err = perform_pr_checkout(
        &fixture.consumer,
        "origin",
        45,
        &PrCheckoutOptions::worktree(fixture.root.join("another-pr-45")),
    )
    .expect_err("branch already in other worktree");
    assert!(
        matches!(err, PrCheckoutError::WorktreeConflict { .. }),
        "{err}"
    );

    // 4) 无效 remote（防参数注入）。
    let err = perform_pr_checkout(
        &fixture.consumer,
        "--upload-pack=evil",
        45,
        &PrCheckoutOptions::branch(),
    )
    .expect_err("invalid remote");
    assert!(matches!(err, PrCheckoutError::InvalidRemote(_)), "{err}");
}

// ---------------------------------------------------------------------------
// fake PrApi（读 + 写记录 + 错误注入）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WriteState {
    open: Vec<PullRequest>,
    details: HashMap<u64, PullRequestDetail>,
    calls: Vec<String>,
    created: Vec<CreatePullRequest>,
    comments: Vec<(u64, String)>,
    reviews: Vec<(u64, CreateReviewRequest)>,
    inline_comments: Vec<(u64, InlineCommentRequest)>,
    metadata: Vec<(u64, UpdatePullRequestMetadata)>,
    merges: Vec<(u64, MergePullRequest)>,
    deleted_branches: Vec<String>,
    closes: Vec<u64>,
    merge_error: Option<GitHubError>,
    delete_error: Option<GitHubError>,
    close_error: Option<GitHubError>,
    create_number: u64,
}

struct FakeWriteApi {
    state: Mutex<WriteState>,
}

impl FakeWriteApi {
    fn new(state: WriteState) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(state),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }
}

impl PrApi for FakeWriteApi {
    fn list_pull_requests(&self, filter: PrFilter) -> Result<Vec<PullRequest>, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("list:{}", filter.as_str()));
        if filter == PrFilter::Open {
            Ok(state.open.clone())
        } else if filter == PrFilter::Closed {
            Ok(state
                .details
                .values()
                .map(|detail| detail.pull.clone())
                .filter(|pr| pr.state == "closed" && !pr.is_merged())
                .collect())
        } else {
            Ok(Vec::new())
        }
    }

    fn pull_requests_for_branch(&self, branch: &str) -> Result<Vec<PullRequest>, GitHubError> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("branch:{branch}"));
        Ok(Vec::new())
    }

    fn pull_request_detail(&self, number: u64) -> Result<PullRequestDetail, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("detail:{number}"));
        state
            .details
            .get(&number)
            .cloned()
            .ok_or_else(|| GitHubError::Http {
                status: 404,
                message: "Not Found".into(),
            })
    }

    fn pull_request_checks(&self, head_sha: &str) -> Result<CheckStatus, GitHubError> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("checks:{head_sha}"));
        Ok(CheckStatus::from_check_runs(vec![CheckRun {
            name: "build".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            ..CheckRun::default()
        }]))
    }

    fn pull_request_files(&self, number: u64) -> Result<PullRequestFiles, GitHubError> {
        self.state
            .lock()
            .unwrap()
            .calls
            .push(format!("files:{number}"));
        Ok(PullRequestFiles {
            files: vec![PullRequestFile {
                filename: "src/lib.rs".into(),
                status: "modified".into(),
                additions: 1,
                deletions: 0,
                changes: 1,
                patch: Some("@@ -1 +1,2 @@\n line\n+added\n".into()),
                ..PullRequestFile::default()
            }],
            truncated: false,
        })
    }

    fn create_pull_request(
        &self,
        request: CreatePullRequest,
    ) -> Result<PullRequestDetail, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("create_pr".into());
        state.created.push(request.clone());
        let number = state.create_number;
        let mut pr = sample_pr(
            number,
            &request.title,
            "open",
            false,
            false,
            request.head.split(':').next_back().unwrap_or("feature/x"),
            "ShiningRay/bosk",
            "ShiningRay/bosk",
        );
        pr.body = request.body.clone();
        pr.draft = request.draft;
        let detail = make_detail(pr.clone());
        state.details.insert(number, detail.clone());
        state.open.push(pr);
        Ok(detail)
    }

    fn create_comment(&self, number: u64, body: &str) -> Result<IssueComment, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("comment".into());
        state.comments.push((number, body.to_string()));
        Ok(IssueComment {
            id: Some(1),
            body: body.to_string(),
            html_url: Some(format!(
                "https://github.com/ShiningRay/bosk/pull/{number}#issuecomment-1"
            )),
            ..IssueComment::default()
        })
    }

    fn create_review(
        &self,
        number: u64,
        request: CreateReviewRequest,
    ) -> Result<ReviewResponse, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("review".into());
        let event = request.event;
        state.reviews.push((number, request));
        Ok(ReviewResponse {
            id: Some(2),
            state: match event {
                ReviewEvent::Approve => "APPROVED",
                ReviewEvent::RequestChanges => "CHANGES_REQUESTED",
                ReviewEvent::Comment => "COMMENTED",
            }
            .to_string(),
            ..ReviewResponse::default()
        })
    }

    fn create_review_comment(
        &self,
        number: u64,
        request: InlineCommentRequest,
    ) -> Result<ReviewComment, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("inline".into());
        let response = ReviewComment {
            id: Some(3),
            path: request.path.clone(),
            line: request.line,
            side: request.side,
            body: request.body.clone(),
            ..ReviewComment::default()
        };
        state.inline_comments.push((number, request));
        Ok(response)
    }

    fn update_metadata(
        &self,
        number: u64,
        request: UpdatePullRequestMetadata,
    ) -> Result<PullRequestDetail, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("update_metadata".into());
        let detail = state.details.get_mut(&number).expect("detail exists");
        if let Some(title) = &request.title {
            detail.pull.title = title.clone();
        }
        if let Some(body) = &request.body {
            detail.pull.body = Some(body.clone());
        }
        if let Some(labels) = &request.labels {
            detail.pull.labels = labels
                .iter()
                .map(|name| Label {
                    name: name.clone(),
                    ..Label::default()
                })
                .collect();
        }
        if let Some(assignees) = &request.assignees {
            detail.assignees = assignees
                .iter()
                .map(|login| User {
                    login: login.clone(),
                    ..User::default()
                })
                .collect();
        }
        if let Some(reviewers) = &request.reviewers {
            detail.requested_reviewers = reviewers
                .iter()
                .map(|login| User {
                    login: login.clone(),
                    ..User::default()
                })
                .collect();
        }
        let response = detail.clone();
        state.metadata.push((number, request));
        Ok(response)
    }

    fn merge_pull_request(
        &self,
        number: u64,
        request: MergePullRequest,
    ) -> Result<MergeResult, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("merge".into());
        if let Some(err) = state.merge_error.clone() {
            return Err(err);
        }
        state.merges.push((number, request.clone()));
        if let Some(detail) = state.details.get_mut(&number) {
            detail.pull.state = "closed".into();
            detail.pull.merged = true;
            detail.pull.merged_at = Some("2027-01-02T03:04:05Z".into());
        }
        let merged_number = number;
        state.open.retain(|pr| pr.number != merged_number);
        Ok(MergeResult {
            sha: Some("merged-sha".into()),
            merged: true,
            message: "Pull Request successfully merged".into(),
        })
    }

    fn delete_branch(&self, branch: &str) -> Result<(), GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("delete_branch:{branch}"));
        if let Some(err) = state.delete_error.clone() {
            return Err(err);
        }
        state.deleted_branches.push(branch.to_string());
        Ok(())
    }

    fn close_pull_request(&self, number: u64) -> Result<PullRequestDetail, GitHubError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push("close".into());
        if let Some(err) = state.close_error.clone() {
            return Err(err);
        }
        state.closes.push(number);
        let detail = state.details.get_mut(&number).expect("detail exists");
        detail.pull.state = "closed".into();
        let response = detail.clone();
        state.open.retain(|pr| pr.number != number);
        Ok(response)
    }
}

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
fn sample_pr(
    number: u64,
    title: &str,
    state: &str,
    draft: bool,
    merged: bool,
    head_branch: &str,
    head_repo: &str,
    base_repo: &str,
) -> PullRequest {
    PullRequest {
        number,
        title: title.to_string(),
        state: state.to_string(),
        draft,
        merged,
        merged_at: merged.then(|| "2027-01-02T03:04:05Z".to_string()),
        user: Some(User {
            login: "alice".into(),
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
            label: Some("ShiningRay:main".to_string()),
            repo: Some(repo_ref(base_repo, false)),
        }),
        html_url: format!("https://github.com/{base_repo}/pull/{number}"),
        body: Some(format!("Body of PR #{number}")),
        created_at: Some("2027-01-01T00:00:00Z".into()),
        updated_at: Some("2027-01-02T04:05:06Z".into()),
        labels: vec![Label {
            id: Some(1),
            name: "area:ui".into(),
            color: Some("1d76db".into()),
            description: None,
        }],
        comments: 1,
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
            login: "reviewer-bob".into(),
            ..User::default()
        }],
        assignees: vec![User {
            login: "assignee-carol".into(),
            ..User::default()
        }],
        milestone: Some(github::Milestone {
            id: Some(9),
            number: Some(1),
            title: "v1.0".into(),
            state: Some("open".into()),
        }),
    }
}

fn base_write_state() -> WriteState {
    let pr1 = sample_pr(
        1,
        "Open PR",
        "open",
        false,
        false,
        "feature/x",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
    );
    let pr66 = sample_pr(
        6,
        "Second Open PR",
        "open",
        false,
        false,
        "feature/y",
        "ShiningRay/bosk",
        "ShiningRay/bosk",
    );
    let mut details = HashMap::new();
    details.insert(1, make_detail(pr1.clone()));
    details.insert(6, make_detail(pr66.clone()));
    WriteState {
        open: vec![pr1, pr66],
        details,
        create_number: 101,
        ..WriteState::default()
    }
}

fn make_hub(
    fixture: &GitFixture,
    fake: Arc<FakeWriteApi>,
) -> (
    Arc<PrHub>,
    Arc<ui_workbench::commit_graph::CommitGraphSession>,
) {
    let session = fixture.session();
    let hub = PrHub::new_with_api(
        Arc::clone(session.engine()),
        session.repo_path().to_path_buf(),
        Arc::clone(&fake) as Arc<dyn PrApi>,
        GitHubRemote {
            host: GitHubHost::github_com(),
            owner: "ShiningRay".into(),
            repo: "bosk".into(),
        },
        vec!["ShiningRay/bosk".into()],
        "origin",
        PrOptions {
            auto_refresh: Duration::ZERO,
            ..PrOptions::default()
        },
    );
    (hub, session)
}

fn wait_ready(hub: &Arc<PrHub>) {
    wait_until("hub ready", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        matches!(snap.phase, PrPhase::Ready { .. })
            && !snap.initializing
            && !snap.list_loading
            && !snap.branch_loading
    });
}

fn wait_write_done(hub: &Arc<PrHub>, action: PrActionKind) -> Arc<PrActionReport> {
    wait_until("write action finished", Duration::from_secs(15), || {
        let snap = hub.snapshot();
        !snap.write_busy
            && snap
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == action)
    });
    wait_until(
        "post-write refresh settled",
        Duration::from_secs(10),
        || {
            // 每轮重新读取快照：finish_write 先置 write_busy=false 再触发
            // refresh_all，用旧快照会偶发永远看不到刷新结束（Windows CI）。
            let snap = hub.snapshot();
            !snap.list_loading
                && !snap.branch_loading
                && !snap.detail_loading
                && !snap.checks_loading
                && !snap.diff_loading
                && !snap.write_busy
        },
    );
    hub.snapshot().action_result.clone().unwrap()
}

// ---------------------------------------------------------------------------
// Hub：写操作请求 + 成功后刷新 + 错误分类
// ---------------------------------------------------------------------------

#[test]
fn hub_write_operations_record_requests_and_refresh_after_success() {
    let fixture = GitFixture::new("hub-writes");
    let fake = FakeWriteApi::new(base_write_state());
    let (hub, _session) = make_hub(&fixture, Arc::clone(&fake));
    wait_ready(&hub);

    // 创建 PR。
    let created = hub.create_pull_request(
        CreatePullRequest::new("Brand new PR", "feature/new", "main")
            .body("hello")
            .draft(true),
    );
    assert!(created);
    let report = wait_write_done(&hub, PrActionKind::CreatePullRequest);
    assert!(report.success, "{}", report.message);
    assert!(report.message.contains("101"));
    assert_eq!(fake.state.lock().unwrap().created.len(), 1);
    assert_eq!(fake.state.lock().unwrap().created[0].head, "feature/new");
    wait_until("created PR selected", Duration::from_secs(10), || {
        hub.snapshot().selected == Some(101)
    });

    // 评论 / 审核 / 行内评论 + suggestion。
    assert!(hub.submit_comment(1, "nice work".into()));
    let report = wait_write_done(&hub, PrActionKind::Comment);
    assert!(report.success, "{}", report.message);
    assert_eq!(
        fake.state.lock().unwrap().comments,
        vec![(1, "nice work".to_string())]
    );

    assert!(hub.submit_review(
        1,
        CreateReviewRequest::new(ReviewEvent::Approve).body("LGTM")
    ));
    let report = wait_write_done(&hub, PrActionKind::Review);
    assert!(report.success, "{}", report.message);
    assert!(report.message.contains("APPROVED"));
    assert_eq!(
        fake.state.lock().unwrap().reviews[0].1.event,
        ReviewEvent::Approve
    );

    let suggestion = github::comment_with_suggestion("请改这里", "let fixed = true;");
    assert!(suggestion.contains("```suggestion\nlet fixed = true;\n```"));
    assert!(
        hub.submit_inline_comment(
            1,
            InlineCommentRequest::new("src/lib.rs", 12, github::CommentSide::Right, suggestion)
                .commit_id("headsha1"),
        )
    );
    let report = wait_write_done(&hub, PrActionKind::InlineComment);
    assert!(report.success, "{}", report.message);
    {
        let state = fake.state.lock().unwrap();
        let inline = &state.inline_comments[0].1;
        assert_eq!(inline.path, "src/lib.rs");
        assert_eq!(inline.line, Some(12));
        assert_eq!(inline.side, Some(github::CommentSide::Right));
        assert!(inline.body.contains("```suggestion"));
    }

    // 更新元数据。
    hub.select_pr(1);
    wait_until(
        "pr1 detail before metadata",
        Duration::from_secs(10),
        || {
            let snap = hub.snapshot();
            snap.selected == Some(1) && snap.detail.is_some() && !snap.detail_loading
        },
    );
    let metadata = UpdatePullRequestMetadata {
        title: Some("Renamed PR".into()),
        body: Some("Updated body".into()),
        base: None,
        reviewers: Some(vec!["reviewer-bob".into(), "reviewer-zoe".into()]),
        assignees: Some(vec!["alice".into()]),
        milestone: Some(2),
        clear_milestone: false,
        labels: Some(vec!["bug".into(), "area:ui".into()]),
    };
    assert!(hub.update_pr_metadata(1, metadata));
    let report = wait_write_done(&hub, PrActionKind::UpdateMetadata);
    assert!(report.success, "{}", report.message);
    assert_eq!(fake.state.lock().unwrap().metadata.len(), 1);
    wait_until(
        "detail refreshed with new title",
        Duration::from_secs(10),
        || {
            hub.snapshot()
                .detail
                .as_ref()
                .is_some_and(|detail| detail.pull.title == "Renamed PR")
        },
    );

    // 合并三策略（fake 每次合并都标记 merged，下一次用全新 fake 状态验证）。
    for (method, expected) in [
        (MergeMethod::Merge, "merge"),
        (MergeMethod::Squash, "squash"),
        (MergeMethod::Rebase, "rebase"),
    ] {
        let fake = FakeWriteApi::new(base_write_state());
        let fixture_method = GitFixture::new(&format!("merge-{expected}"));
        let (hub, _session) = make_hub(&fixture_method, Arc::clone(&fake));
        wait_ready(&hub);
        hub.select_pr(1);
        wait_until("detail loaded", Duration::from_secs(10), || {
            hub.snapshot().detail.is_some()
        });
        assert!(hub.merge_pr(1, MergePullRequest::new(method), true));
        let report = wait_write_done(&hub, PrActionKind::Merge);
        assert!(report.success, "{}", report.message);
        assert!(report.message.contains(expected), "{}", report.message);
        assert!(
            report.message.contains("已删除远程分支 feature/x"),
            "{}",
            report.message
        );
        let state = fake.state.lock().unwrap();
        assert_eq!(state.merges[0].1.merge_method, method);
        assert_eq!(state.deleted_branches, vec!["feature/x".to_string()]);
        drop(state);
        // 合并成功后刷新：PR 从 open 列表移出、详情变 merged。
        wait_until("merged detail refreshed", Duration::from_secs(10), || {
            hub.snapshot()
                .detail
                .as_ref()
                .is_some_and(|detail| detail.pull.is_merged())
        });
    }

    // 关闭 PR。
    let fixture_close = GitFixture::new("hub-close");
    let fake = FakeWriteApi::new(base_write_state());
    let (hub, _session) = make_hub(&fixture_close, Arc::clone(&fake));
    wait_ready(&hub);
    hub.select_pr(1);
    wait_until("close detail loaded", Duration::from_secs(10), || {
        hub.snapshot().detail.is_some()
    });
    assert!(hub.close_pr(1));
    let report = wait_write_done(&hub, PrActionKind::ClosePullRequest);
    assert!(report.success, "{}", report.message);
    assert!(report.message.contains("closed"));
    assert_eq!(fake.state.lock().unwrap().closes, vec![1]);
    wait_until("closed detail refreshed", Duration::from_secs(10), || {
        hub.snapshot()
            .detail
            .as_ref()
            .is_some_and(|detail| detail.pull.state == "closed")
    });
}

#[test]
fn hub_merge_errors_are_classified_and_do_not_fake_success() {
    let fixture = GitFixture::new("hub-errors");
    let cases = [
        (
            GitHubError::Http {
                status: 405,
                message: "Required status checks must pass before merging".into(),
            },
            PrErrorKind::RequiredChecks,
            "必需的状态检查",
        ),
        (
            GitHubError::Http {
                status: 405,
                message: "At least 1 approving review is required by reviewers with write access."
                    .into(),
            },
            PrErrorKind::BranchProtection,
            "分支保护规则阻止",
        ),
        (
            GitHubError::Http {
                status: 409,
                message: "Head branch was modified. Review and try the merge again.".into(),
            },
            PrErrorKind::Conflict,
            "不可合并",
        ),
        (
            GitHubError::Http {
                status: 403,
                message: "Resource not accessible by integration".into(),
            },
            PrErrorKind::PermissionDenied,
            "权限不足",
        ),
        (
            GitHubError::Http {
                status: 422,
                message: "Validation Failed".into(),
            },
            PrErrorKind::Validation,
            "校验失败",
        ),
        (
            GitHubError::RateLimited {
                reset_at: Some(4_000_000_000),
            },
            PrErrorKind::RateLimited,
            "速率限制",
        ),
    ];
    for (error, expected_kind, expected_text) in cases {
        let fake = FakeWriteApi::new(base_write_state());
        fake.state.lock().unwrap().merge_error = Some(error.clone());
        let (hub, _session) = make_hub(&fixture, Arc::clone(&fake));
        wait_ready(&hub);
        hub.select_pr(1);
        wait_until("detail loaded", Duration::from_secs(10), || {
            hub.snapshot().detail.is_some()
        });
        assert!(hub.merge_pr(1, MergePullRequest::new(MergeMethod::Squash), true));
        let report = wait_write_done(&hub, PrActionKind::Merge);
        assert!(!report.success);
        assert_eq!(report.error_kind, Some(expected_kind), "{}", report.message);
        assert!(
            report.message.contains(expected_text),
            "expected {expected_text} in {}",
            report.message
        );
        // 错误分支不删除分支、不刷新为 merged；rate limit 退避被记录。
        let state = fake.state.lock().unwrap();
        assert!(state.deleted_branches.is_empty());
        assert!(state.merges.is_empty());
        drop(state);
        if expected_kind == PrErrorKind::RateLimited {
            assert!(hub.snapshot().rate_limited_until.is_some());
        }
    }
}

// ---------------------------------------------------------------------------
// GPUI：动作按钮 + 确认对话框 + 校验 + 刷新
// ---------------------------------------------------------------------------

fn init_app(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let _ = gpui_kit::base::Theme::global_mut(cx);
    });
}

#[gpui_kit::test]
fn pr_panel_actions_require_confirmation_and_run_all_paths(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = GitFixture::new("ui-actions");
    // 准备 PR #70 / #71 的真实 refs（给 checkout / worktree 用）。
    fixture.push_pr_commit(70, "from-pr-70.txt", "pr70\n");
    fixture.push_pr_commit(71, "from-pr-71.txt", "pr71\n");
    let fake = FakeWriteApi::new(base_write_state());
    let (hub, session) = make_hub(&fixture, Arc::clone(&fake));
    wait_ready(&hub);
    hub.select_pr(1);
    wait_until("detail + checks + diff", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(1)
            && snap.detail.is_some()
            && snap.checks.is_some()
            && snap.diff.is_some()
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
        .expect("render PR panel with actions");
    cx.update_window(handle, |_root, window, _cx| {
        for id in [
            "pr-action-checkout",
            "pr-action-worktree",
            "pr-action-comment",
            "pr-action-review",
            "pr-action-inline",
            "pr-action-edit",
            "pr-action-merge",
            "pr-action-close",
            "pr-new-pr",
        ] {
            assert!(
                window
                    .find(ElementId::Name(SharedString::from(id)))
                    .visible(),
                "action control {id} must be visible"
            );
        }
    })
    .expect("find action controls");

    // ---- 评论：打开对话框不调用 API；空内容校验失败；确认后才调用 ----
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-action-comment")), cx);
    })
    .expect("click comment action");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).dialog_kind(),
            Some(ui_workbench::pr_panel::PrDialogKind::Comment)
        );
    });
    assert!(
        !fake.calls().iter().any(|call| call == "comment"),
        "opening dialog must not call write API"
    );
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render comment dialog");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-dialog-confirm")))
                .visible(),
            "confirm button visible"
        );
    })
    .expect("find confirm");
    // 空评论确认：对话框保留并显示校验错误。
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("click confirm empty comment");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render validation error");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).dialog_kind(),
            Some(ui_workbench::pr_panel::PrDialogKind::Comment)
        );
        assert!(panel.read(cx).dialog_error().unwrap().contains("不能为空"));
    });
    assert!(!fake.calls().iter().any(|call| call == "comment"));
    // 填入内容 → 确认 → 写 API + 刷新。
    cx.update_window(handle, |_root, window, cx| {
        panel.update(cx, |panel, cx| {
            assert!(panel.set_dialog_text("body", "UI comment body", window, cx));
        });
    })
    .expect("set comment body");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("click confirm comment");
    wait_until("comment action recorded", Duration::from_secs(10), || {
        fake.calls().iter().any(|call| call == "comment")
            && hub
                .snapshot()
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::Comment)
    });
    wait_until("comment refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.list_loading && !snap.detail_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
    });
    assert_eq!(
        fake.state.lock().unwrap().comments,
        vec![(1, "UI comment body".to_string())]
    );
    let calls_before_create = fake.calls().len();
    assert!(
        fake.calls()
            .iter()
            .filter(|c| c.as_str() == "list:open")
            .count()
            >= 2
    );

    // ---- 创建 PR 对话框：字段 + draft + 确认 ----
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-new-pr")), cx);
    })
    .expect("click new PR");
    cx.update_window(handle, |_root, window, cx| {
        panel.update(cx, |panel, cx| {
            assert!(panel.set_dialog_text("title", "UI created PR", window, cx));
            assert!(panel.set_dialog_text("head", "feature/ui", window, cx));
            assert!(panel.set_dialog_text("base", "main", window, cx));
            assert!(panel.set_dialog_text("body", "Created from UI test", window, cx));
        });
    })
    .expect("fill create PR dialog");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-draft")), cx);
    })
    .expect("toggle draft");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render create PR dialog");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm create PR");
    wait_until("created PR recorded", Duration::from_secs(10), || {
        fake.calls().iter().any(|call| call == "create_pr")
            && hub.snapshot().action_result.as_ref().is_some_and(|report| {
                report.action == PrActionKind::CreatePullRequest && report.success
            })
    });
    wait_until("create refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.list_loading && !snap.detail_loading
    });
    let created = fake.state.lock().unwrap().created[0].clone();
    assert_eq!(created.title, "UI created PR");
    assert_eq!(created.head, "feature/ui");
    assert_eq!(created.base, "main");
    assert_eq!(created.body.as_deref(), Some("Created from UI test"));
    assert!(created.draft);
    assert!(fake.calls().len() > calls_before_create);
    wait_until("new PR selected", Duration::from_secs(10), || {
        hub.snapshot().selected == Some(101)
    });

    // ---- 合并（squash + 删除分支）：先展示影响，确认后执行 ----
    hub.select_pr(1);
    wait_until("pr1 detail reloaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(1) && snap.detail.is_some() && !snap.detail_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render before merge");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-action-merge")), cx);
    })
    .expect("open merge dialog");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render merge dialog");
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-merge-impact")))
                .visible(),
            "merge strategy impact must be shown before merge"
        );
    })
    .expect("find merge impact");
    assert!(!fake.calls().iter().any(|call| call == "merge"));
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("pr-dialog-merge-squash")),
            cx,
        );
        window.click(
            ElementId::Name(SharedString::from("pr-dialog-delete-branch")),
            cx,
        );
    })
    .expect("choose squash + delete branch");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("rerender merge dialog");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm merge");
    wait_until("merge recorded", Duration::from_secs(10), || {
        fake.calls().iter().any(|call| call == "merge")
            && hub
                .snapshot()
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::Merge && report.success)
    });
    wait_until("merge refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.list_loading && !snap.detail_loading
    });
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.merges.len(), 1);
        assert_eq!(state.merges[0].1.merge_method, MergeMethod::Squash);
        assert_eq!(state.merges[0].1.sha.as_deref(), Some("headsha1"));
        assert_eq!(state.deleted_branches, vec!["feature/x".to_string()]);
    }

    // ---- 合并错误（required checks）：明确展示原因、不绕过 ----
    let fake2 = FakeWriteApi::new(base_write_state());
    fake2.state.lock().unwrap().merge_error = Some(GitHubError::Http {
        status: 405,
        message: "Required status checks must pass before merging".into(),
    });
    let (hub2, _session2) = make_hub(&fixture, Arc::clone(&fake2));
    wait_ready(&hub2);
    hub2.select_pr(6);
    wait_until("hub2 detail", Duration::from_secs(10), || {
        hub2.snapshot().detail.is_some()
    });
    let mut handle2 = None;
    let (panel2, cx2) = cx.add_window_view(|window, cx| {
        handle2 = Some(window.window_handle());
        PullRequestPanel::with_hub(window, cx, Arc::clone(&hub2), None)
    });
    cx2.update_entity(&panel2, |panel, cx| {
        panel.poll(cx);
    });
    let window2 = handle2.unwrap();
    cx2.update_window(window2, |_root, window, cx| window.render_frame(cx))
        .unwrap();
    cx2.update_window(window2, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-action-merge")), cx);
    })
    .unwrap();
    cx2.update_window(window2, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .unwrap();
    wait_until("merge error shown", Duration::from_secs(10), || {
        let snap = hub2.snapshot();
        !snap.write_busy
            && snap
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::Merge && !report.success)
    });
    cx2.update_entity(&panel2, |panel, cx| {
        panel.poll(cx);
    });
    cx2.update_window(window2, |_root, window, cx| window.render_frame(cx))
        .unwrap();
    cx2.update_window(window2, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-action-result")))
                .visible(),
            "classified merge error must be visible"
        );
    })
    .unwrap();
    cx2.read(|cx| {
        let report = panel2.read(cx).last_action().expect("action report");
        assert!(!report.success);
        assert_eq!(report.error_kind, Some(PrErrorKind::RequiredChecks));
        assert!(report.message.contains("必需的状态检查"));
    });
    assert!(
        fake2.state.lock().unwrap().merges.is_empty(),
        "blocked merge must not be treated as merged"
    );

    // ---- 关闭 PR ----
    hub.select_pr(6);
    wait_until("pr6 detail reloaded", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(6) && snap.detail.is_some() && !snap.detail_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render before close");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-action-close")), cx);
    })
    .expect("open close dialog");
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render close dialog");
    assert!(!fake.calls().iter().any(|call| call == "close"));
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm close");
    wait_until("close recorded", Duration::from_secs(10), || {
        fake.calls().iter().any(|call| call == "close")
            && hub
                .snapshot()
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::ClosePullRequest)
    });
    wait_until("close refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.list_loading && !snap.detail_loading
    });
    assert_eq!(fake.state.lock().unwrap().closes, vec![6]);
}

// ---------------------------------------------------------------------------
// GPUI：checkout + worktree 显式确认 + workbench 打开 worktree 标签
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn pr_panel_checkout_and_worktree_open_tab_in_workbench(cx: &mut TestAppContext) {
    init_app(cx);
    let fixture = GitFixture::new("ui-checkout");
    fixture.push_pr_commit(70, "from-pr-70.txt", "pr70\n");
    fixture.push_pr_commit(71, "from-pr-71.txt", "pr71\n");
    let fake = FakeWriteApi::new(base_write_state());
    let (hub, session) = make_hub(&fixture, Arc::clone(&fake));
    wait_ready(&hub);
    // Hub 的列表里注入 #70/#71，便于选择（只读 fake 列表仍返回 #1/#6；直接选 70 也可以，
    // 但 panel 详情动作条依赖 selected；这里用 select_pr(70) 触发详情 404，
    // 所以改为把详情补充进 fake）。
    {
        let mut state = fake.state.lock().unwrap();
        for number in [70u64, 71] {
            let pr = sample_pr(
                number,
                &format!("PR {number}"),
                "open",
                false,
                false,
                &format!("feature/{number}"),
                "ShiningRay/bosk",
                "ShiningRay/bosk",
            );
            state.open.push(pr.clone());
            state.details.insert(number, make_detail(pr));
        }
    }
    hub.refresh_all();
    wait_until("list refreshed", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.list_loading && !snap.branch_loading && snap.list.iter().any(|pr| pr.number == 70)
    });
    hub.select_pr(70);
    wait_until("pr70 detail", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(70) && snap.detail.is_some() && !snap.detail_loading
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
    let handle = window_handle.unwrap();
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .unwrap();

    // Checkout PR #70 到本地分支 pr-70（显式确认）。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("pr-action-checkout")),
            cx,
        );
    })
    .expect("open checkout dialog");
    assert!(
        !git_allow_fail(
            &fixture.consumer,
            &["rev-parse", "--verify", "--quiet", "refs/heads/pr-70"]
        ),
        "opening dialog must not checkout yet"
    );
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .expect("render checkout dialog");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm checkout");
    wait_until("checkout completed", Duration::from_secs(20), || {
        hub.snapshot()
            .action_result
            .as_ref()
            .is_some_and(|report| report.action == PrActionKind::Checkout && report.success)
            && !hub.snapshot().write_busy
    });
    assert!(git_allow_fail(
        &fixture.consumer,
        &["rev-parse", "--verify", "--quiet", "refs/heads/pr-70"]
    ));
    assert_eq!(
        std::fs::read_to_string(fixture.consumer.join("from-pr-70.txt")).unwrap(),
        "pr70\n"
    );
    assert_eq!(
        hub.snapshot().checkout_result.as_ref().unwrap().branch,
        "pr-70"
    );

    // 切回 main 并打开 PR #71 的 worktree。
    git(&fixture.consumer, &["checkout", "-q", "main"]);
    hub.select_pr(71);
    wait_until("pr71 detail", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        snap.selected == Some(71) && snap.detail.is_some() && !snap.detail_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .unwrap();
    // 关闭可能已打开的对话框（无），点击 worktree 动作。
    cx.update_window(handle, |_root, window, cx| {
        window.click(
            ElementId::Name(SharedString::from("pr-action-worktree")),
            cx,
        );
    })
    .expect("open worktree dialog");
    let worktree_path = fixture.root.join("consumer-pr-71");
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).dialog_kind(),
            Some(ui_workbench::pr_panel::PrDialogKind::Worktree)
        );
    });
    cx.update_window(handle, |_root, window, cx| {
        panel.update(cx, |panel, cx| {
            assert!(panel.set_dialog_text(
                "path",
                worktree_path.to_string_lossy().into_owned(),
                window,
                cx
            ));
        });
    })
    .expect("set worktree path");
    cx.update_window(handle, |_root, window, cx| {
        window.click(ElementId::Name(SharedString::from("pr-dialog-confirm")), cx);
    })
    .expect("confirm worktree");
    wait_until(
        "worktree checkout completed",
        Duration::from_secs(20),
        || {
            hub.snapshot()
                .action_result
                .as_ref()
                .is_some_and(|report| report.action == PrActionKind::OpenWorktree && report.success)
                && !hub.snapshot().write_busy
        },
    );
    assert_eq!(
        std::fs::read_to_string(worktree_path.join("from-pr-71.txt")).unwrap(),
        "pr71\n"
    );
    // 当前工作区仍在 main。
    assert_eq!(
        git(&fixture.consumer, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    // 成功刷新后面板可显示“在 workbench 打开该 worktree”按钮。
    wait_until("worktree refresh settled", Duration::from_secs(10), || {
        let snap = hub.snapshot();
        !snap.write_busy && !snap.list_loading && !snap.detail_loading && !snap.checks_loading
    });
    cx.update_entity(&panel, |panel, cx| {
        panel.poll(cx);
        cx.notify();
    });
    cx.update_window(handle, |_root, window, cx| window.render_frame(cx))
        .unwrap();
    cx.update_window(handle, |_root, window, _cx| {
        assert!(
            window
                .find(ElementId::Name(SharedString::from("pr-open-worktree-tab")))
                .visible(),
            "open worktree tab button visible"
        );
    })
    .expect("find open worktree tab");

    // 验证 WorkbenchView::open_repo_tab 可以切到该 worktree 仓库标签。
    let state_dir = fixture.root.join("wb-state");
    let layout_store = ui_workbench::LayoutStore::new(&state_dir);
    let mut wb_handle = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        wb_handle = Some(window.window_handle());
        ui_workbench::WorkbenchView::new(
            layout_store,
            vec![fixture.consumer.clone()],
            None,
            window,
            cx,
        )
    });
    let wb_window = wb_handle.unwrap();
    cx.update_window(wb_window, |_root, window, cx| {
        view.update(cx, |view, cx| {
            let ix = view.open_repo_tab(worktree_path.clone(), window, cx);
            assert_eq!(ix, 1);
        });
    })
    .unwrap();
    cx.read(|cx| {
        let paths = view.read(cx).tab_paths();
        assert_eq!(paths.first().unwrap(), &fixture.consumer);
        assert_eq!(paths.get(1).unwrap(), &worktree_path);
    });
}

// 供测试编译检查：不直接依赖内部结构。
#[allow(dead_code)]
fn _assert_types(_: Option<Arc<PrActionReport>>) {}
