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
//! - [`store`]：token 只进 OS keychain（keyring 4.2.0，与 git-engine 同后端）；
//!   settings 只存 host/login 元数据。
//! - [`secret`]：token 包装（`Debug`/`Display` 脱敏；错误消息兜底替换）。
//!
//! # 安全红线
//! - token 只在 `Authorization: Bearer` 请求头与 keychain 中出现；不进 URL、
//!   日志、`Debug`、错误消息；
//! - 任何 API 写操作都不自动重试/自动执行；rate limit 只返回分类与退避时长，
//!   由调用方决定；
//! - GitHub App User Access Token（8h）仅预留 [`auth::AuthMethod::GitHubAppUser`]。

pub mod auth;
pub mod client;
pub mod error;
pub mod host;
pub mod models;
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
pub use client::{
    ApiResponse, GitHubClient, PR_FILES_MAX_PAGES, PR_FILES_PAGE_SIZE, PR_LIST_MAX_PAGES,
    PR_LIST_PAGE_SIZE, RateLimit, rate_limit_backoff,
};
pub use error::{DeviceFlowError, GitHubError};
pub use host::GitHubHost;
pub use models::{
    AuthenticatedUser, BranchRef, CheckRun, CheckRunsResponse, CheckState, CheckStatus,
    CombinedStatusResponse, CommitStatus, Label, Milestone, PrFilter, PrState, PullRequest,
    PullRequestDetail, PullRequestFile, PullRequestFiles, RepositoryRef, User,
};
pub use pr_ops::{
    CommentSide, CreatePullRequest, CreateReviewRequest, InlineCommentRequest, IssueComment,
    MergeMethod, MergePullRequest, MergeResult, PrErrorKind, ReviewComment, ReviewCommentInput,
    ReviewEvent, ReviewResponse, UpdatePullRequestMetadata, classify_pr_error,
    comment_with_suggestion, describe_pr_error, suggestion_block,
};
pub use secret::SecretToken;
pub use store::{
    GITHUB_KEYCHAIN_SERVICE, KeyringTokenStore, MemoryTokenStore, StoreError, TokenStore,
    delete_host_token, load_host_token, save_host_token,
};
