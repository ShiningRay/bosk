//! GitHub 集成基础（issue #65 / docs/plan.md §10.14，需求⑫）。
//!
//! # 模块
//! - [`auth`]：OAuth 2.0 Device Flow 状态机、Fine-grained PAT 校验、`gh auth
//!   token` 导入；`client_id` 可配（settings / `BOSK_GITHUB_CLIENT_ID`）。
//! - [`client`]：REST（GET/POST/PATCH）+ GraphQL 客户端；ETag 条件请求缓存
//!   （`If-None-Match` → 304 复用 body）；rate limit 解析与 403/429 分类。
//! - [`host`]：GitHub.com 与 GitHub Enterprise 端点（host 级配置）。
//! - [`models`]：PR 列表/详情、checks 状态的 serde 模型（供 #66 使用）。
//! - [`pr_ops`]：PR 写操作（创建 / 评论 / 审核 / 行内评论 / suggestion /
//!   元数据更新 / 合并三策略 / 关闭 / 删除分支）与错误分类（#67）。
//! - [`notifications`]：高信号通知事件模型 + 状态快照差异检测（review
//!   requested / approved / changes requested / checks failed）与 GraphQL
//!   轮询查询（#68）。
//! - [`my_work`]：跨仓库 My Work 收件箱（一次 GraphQL 拉取我的 PR / 待我
//!   review / assigned + 客户端筛选，#68）。
//! - [`checks`]：checks rerun 计划与 REST 请求（Actions workflow run
//!   rerun / rerun-failed-jobs、check-run rerequest，#68）。
//! - [`links`]：commit 消息 `#123` 链接解析（#68）。
//! - [`branch_cleanup`]：已合并 PR 匹配本地分支（squash/rebase merge）与
//!   删除参数生成（#68）。
//! - [`store`]：token 只进 OS keychain（keyring 4.2.0，与 git-engine 同后端）；
//!   settings 只存 host/login 元数据；多账号 `AccountManager` 以
//!   `<state-dir>/github-accounts.json` 存账号索引（仅 host/login/account_id，
//!   **不含 token**），keychain account 为 `<host>/<login>`，提供
//!   `list_accounts` / `add_account` / `remove_account` / `forget_all`。
//! - [`secret`]：token 包装（`Debug`/`Display` 脱敏；错误消息兜底替换）。
//! - 签名公钥与提交验证（#105）：`GET/POST/DELETE /user/gpg_keys`、
//!   `GET/POST/DELETE /user/ssh_signing_keys`、`GET` commit 详情解析
//!   `commit.verification`（[`CommitVerification`]：verified / reason /
//!   verified_at / signature / payload）。
//!
//! # 安全红线
//! - token 只在 `Authorization: Bearer` 请求头与 keychain 中出现；不进 URL、
//!   日志、`Debug`、错误消息；
//! - 任何 API 写操作都不自动重试/自动执行；rate limit 只返回分类与退避时长，
//!   由调用方决定；
//! - GitHub App User Access Token（8h）仅预留 [`auth::AuthMethod::GitHubAppUser`]。

pub mod auth;
pub mod branch_cleanup;
pub mod checks;
pub mod client;
pub mod error;
pub mod host;
pub mod links;
pub mod models;
pub mod my_work;
pub mod notifications;
pub mod pr_ops;
pub mod secret;
pub mod store;

pub use auth::{
    AuthMethod, DEFAULT_CLIENT_ID_ENV, DEFAULT_DEVICE_FLOW_SCOPES, DEVICE_FLOW_DEFAULT_EXPIRES_IN,
    DEVICE_FLOW_DEFAULT_INTERVAL, DeviceFlow, DeviceFlowClock, DeviceFlowPoll, DeviceFlowStart,
    DeviceToken, GH_CLI_DEFAULT_PROGRAM, GhCli, SLOW_DOWN_INCREMENT_SECS, SystemClock,
    connect_with_device_token, connect_with_gh_cli, connect_with_pat, resolve_client_id,
    resolve_client_id_from_env, validate_token,
};
pub use branch_cleanup::{
    BranchCleanupItem, CleanupSuggestion, DEFAULT_PROTECTED_BRANCHES, LocalBranchInfo,
    build_branch_cleanup, confirm_branch_delete_args, delete_branch_args, pr_matches_branch,
    validate_branch_name,
};
pub use checks::{
    RerunMode, RerunPlan, RerunRequest, execute_rerun_plan, extract_workflow_run_id,
    plan_check_rerun,
};
pub use client::{
    ApiResponse, GitHubClient, PR_FILES_MAX_PAGES, PR_FILES_PAGE_SIZE, PR_LIST_MAX_PAGES,
    PR_LIST_PAGE_SIZE, RateLimit, rate_limit_backoff,
};
pub use error::{DeviceFlowError, GitHubError};
pub use host::GitHubHost;
pub use links::{
    CommitTextSegment, IssueRef, issue_url, parse_commit_issue_refs, scan_issue_refs,
    split_issue_segments,
};
pub use models::{
    AuthenticatedUser, BranchRef, CheckRun, CheckRunsResponse, CheckState, CheckStatus,
    CombinedStatusResponse, CommitStatus, CommitVerification, GpgKey, Label, Milestone, PrFilter,
    PrState, PullRequest, PullRequestDetail, PullRequestFile, PullRequestFiles, RepositoryRef,
    SshSigningKey, User, ssh_key_blob,
};
pub use my_work::{
    MY_WORK_PAGE_SIZE, MY_WORK_QUERY, MyWorkCategory, MyWorkFilter, MyWorkItem, filter_my_work,
    my_work_variables,
};
pub use notifications::{
    NotificationDetector, NotificationEvent, NotificationKind, PrWatchState, ReviewSignal,
    ReviewVerdict, WATCH_PR_MAX_PAGES, WATCH_PR_PAGE_SIZE,
};
pub use pr_ops::{
    CommentSide, CreatePullRequest, CreateReviewRequest, InlineCommentRequest, IssueComment,
    MergeMethod, MergePullRequest, MergeResult, PrErrorKind, ReviewComment, ReviewCommentInput,
    ReviewEvent, ReviewResponse, UpdatePullRequestMetadata, classify_pr_error,
    comment_with_suggestion, describe_pr_error, suggestion_block,
};
pub use secret::SecretToken;
pub use store::{
    ACCOUNTS_INDEX_VERSION, AccountManager, AccountRecord, GITHUB_ACCOUNTS_FILE,
    GITHUB_KEYCHAIN_SERVICE, KeyringTokenStore, MemoryTokenStore, StoreError, TokenStore,
    delete_host_token, load_host_token, multi_account_keychain_account, save_host_token,
};
