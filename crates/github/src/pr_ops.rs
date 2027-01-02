//! PR 写操作 API（issue #67 / docs/plan.md §10.14 P2）。
//!
//! # 范围
//! - 创建 PR（`POST /repos/{owner}/{repo}/pulls`，title/body/head/base/draft）；
//! - 普通评论（`POST /repos/{owner}/{repo}/issues/{number}/comments`）；
//! - 审核（`POST /repos/{owner}/{repo}/pulls/{number}/reviews`：approve /
//!   request changes / comment，可带行内评论数组）；
//! - 行内评论（`POST /repos/{owner}/{repo}/pulls/{number}/comments`：
//!   path + line + side + body）；
//! - GitHub suggestion 代码建议块（```` ```suggestion ```` 围栏）；
//! - 更新元数据（title/body/base → PATCH pull；labels/assignees/milestone →
//!   PATCH issue；reviewers → POST/DELETE requested_reviewers）；
//! - 合并（`PUT /repos/{owner}/{repo}/pulls/{number}/merge`：merge commit /
//!   squash / rebase + 可选 commit title/message/sha；删除分支另走
//!   `DELETE /repos/{owner}/{repo}/git/refs/heads/{branch}`）；
//! - 关闭 / 重新打开 PR（`PATCH /repos/{owner}/{repo}/pulls/{number}`）。
//!
//! # 红线
//! - 本模块只构造并发送请求；**绝不自动调用**，由调用方（UI 显式确认）触发；
//! - 合并只按用户选择的策略发送请求，不绕过分支保护 / 必需 checks，
//!   不提供 force / admin 覆盖参数；
//! - 错误分类（[`classify_pr_error`] / [`describe_pr_error`]）不回显 token
//!   （底层 HTTP 错误消息已脱敏）。

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::client::GitHubClient;
use crate::error::GitHubError;
use crate::models::{PullRequestDetail, User};

/// 创建 PR 请求体（`POST /repos/{owner}/{repo}/pulls`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePullRequest {
    pub title: String,
    /// head 分支；fork PR 可用 `owner:branch`。
    pub head: String,
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub draft: bool,
}

impl CreatePullRequest {
    pub fn new(title: impl Into<String>, head: impl Into<String>, base: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            head: head.into(),
            base: base.into(),
            body: None,
            draft: false,
        }
    }

    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn draft(mut self, draft: bool) -> Self {
        self.draft = draft;
        self
    }
}

/// issue / PR 普通评论（`POST /repos/{owner}/{repo}/issues/{number}/comments`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct IssueComment {
    pub id: Option<u64>,
    pub body: String,
    pub html_url: Option<String>,
    pub user: Option<User>,
    pub created_at: Option<String>,
}

/// 审核事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

impl ReviewEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
            Self::Comment => "COMMENT",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Approve => "Approve（批准）",
            Self::RequestChanges => "Request changes（要求修改）",
            Self::Comment => "Comment（仅评论）",
        }
    }
}

impl Serialize for ReviewEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReviewEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.trim().to_ascii_uppercase().as_str() {
            "APPROVE" => Ok(Self::Approve),
            "REQUEST_CHANGES" => Ok(Self::RequestChanges),
            "COMMENT" => Ok(Self::Comment),
            _ => Ok(Self::Comment),
        }
    }
}

/// 行内评论的行侧（diff 的旧/新行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommentSide {
    Left,
    Right,
}

impl CommentSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }
}

impl Serialize for CommentSide {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CommentSide {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw.trim().eq_ignore_ascii_case("LEFT") {
            Ok(Self::Left)
        } else {
            Ok(Self::Right)
        }
    }
}

/// 审核请求里的单条行内评论（`reviews[].comments[]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReviewCommentInput {
    pub path: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<CommentSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_side: Option<CommentSide>,
}

impl ReviewCommentInput {
    pub fn new(
        path: impl Into<String>,
        line: u64,
        side: CommentSide,
        body: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            body: body.into(),
            line: Some(line),
            side: Some(side),
            start_line: None,
            start_side: None,
        }
    }
}

/// 创建审核请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateReviewRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub event: ReviewEvent,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub comments: Vec<ReviewCommentInput>,
}

impl CreateReviewRequest {
    pub fn new(event: ReviewEvent) -> Self {
        Self {
            body: None,
            event,
            comments: Vec::new(),
        }
    }

    pub fn body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn comment(mut self, comment: ReviewCommentInput) -> Self {
        self.comments.push(comment);
        self
    }
}

/// 行内评论请求体（`POST /repos/{owner}/{repo}/pulls/{number}/comments`）。
///
/// GitHub 要求新建行内评论时提供 `commit_id`（配 `line` + `side`）；
/// 回复已有评论时可改用 `in_reply_to`（本模型不包含该字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineCommentRequest {
    pub body: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<CommentSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_side: Option<CommentSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<String>,
}

impl InlineCommentRequest {
    pub fn new(
        path: impl Into<String>,
        line: u64,
        side: CommentSide,
        body: impl Into<String>,
    ) -> Self {
        Self {
            body: body.into(),
            path: path.into(),
            line: Some(line),
            side: Some(side),
            start_line: None,
            start_side: None,
            commit_id: None,
        }
    }

    pub fn commit_id(mut self, commit_id: impl Into<String>) -> Self {
        self.commit_id = Some(commit_id.into());
        self
    }
}

/// 审核响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReviewResponse {
    pub id: Option<u64>,
    pub state: String,
    pub body: Option<String>,
    pub html_url: Option<String>,
    pub user: Option<User>,
}

/// 行内评论响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ReviewComment {
    pub id: Option<u64>,
    pub path: String,
    pub line: Option<u64>,
    pub side: Option<CommentSide>,
    pub body: String,
    pub html_url: Option<String>,
    pub commit_id: Option<String>,
    pub user: Option<User>,
}

/// 生成 GitHub suggestion 代码建议块（```` ```suggestion ```` 围栏）。
///
/// 输出形如：
/// ````text
/// ```suggestion
/// let x = 1;
/// ```
/// ````
/// 末尾不带多余换行；替换代码末尾的换行会被收敛以避免破坏围栏。
pub fn suggestion_block(replacement: &str) -> String {
    let trimmed = replacement.trim_end_matches(['\n', '\r']);
    format!("```suggestion\n{trimmed}\n```")
}

/// 评论 + 可选 suggestion 块（评论为空时仅生成 suggestion 块）。
pub fn comment_with_suggestion(comment: &str, replacement: &str) -> String {
    let block = suggestion_block(replacement);
    let comment = comment.trim();
    if comment.is_empty() {
        block
    } else {
        format!("{comment}\n\n{block}")
    }
}

/// 更新 PR 元数据请求。字段为 `None` 表示不修改。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdatePullRequestMetadata {
    pub title: Option<String>,
    pub body: Option<String>,
    pub base: Option<String>,
    /// 目标 requested reviewers 集合（替换语义：新增缺失的、移除多余的）。
    pub reviewers: Option<Vec<String>>,
    pub assignees: Option<Vec<String>>,
    /// milestone number。
    pub milestone: Option<u64>,
    /// 清空 milestone（`milestone: null`）；与 `milestone` 互斥。
    pub clear_milestone: bool,
    pub labels: Option<Vec<String>>,
}

impl UpdatePullRequestMetadata {
    /// 是否没有任何待更新字段。
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.body.is_none()
            && self.base.is_none()
            && self.reviewers.is_none()
            && self.assignees.is_none()
            && self.milestone.is_none()
            && !self.clear_milestone
            && self.labels.is_none()
    }
}

#[derive(Serialize)]
struct PullPatch<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a str>,
}

#[derive(Serialize)]
struct IssuePatch<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    assignees: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    milestone: Option<Option<u64>>,
}

#[derive(Serialize)]
struct ReviewersPayload<'a> {
    reviewers: &'a [String],
    team_reviewers: &'a [String],
}

/// PR 合并策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MergeMethod {
    #[default]
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "Merge commit（创建合并提交）",
            Self::Squash => "Squash（压缩为单个提交）",
            Self::Rebase => "Rebase（线性重放提交）",
        }
    }
}

impl Serialize for MergeMethod {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MergeMethod {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "squash" => Ok(Self::Squash),
            "rebase" => Ok(Self::Rebase),
            _ => Ok(Self::Merge),
        }
    }
}

/// 合并 PR 请求体（`PUT /repos/{owner}/{repo}/pulls/{number}/merge`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MergePullRequest {
    pub merge_method: MergeMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    /// 可选：要求 merge 时 head sha 仍等于该值（防并发变更）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
}

impl MergePullRequest {
    pub fn new(merge_method: MergeMethod) -> Self {
        Self {
            merge_method,
            commit_title: None,
            commit_message: None,
            sha: None,
        }
    }
}

/// 合并响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MergeResult {
    pub sha: Option<String>,
    pub merged: bool,
    pub message: String,
}

/// PR 写操作错误分类（面向 UI 展示；不改变底层 [`GitHubError`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrErrorKind {
    AuthExpired,
    PermissionDenied,
    NotFound,
    AlreadyMerged,
    BranchProtection,
    RequiredChecks,
    Conflict,
    Validation,
    RateLimited,
    Network,
    Other,
}

impl PrErrorKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::AuthExpired => "认证失效",
            Self::PermissionDenied => "权限不足",
            Self::NotFound => "PR 不存在",
            Self::AlreadyMerged => "PR 已合并",
            Self::BranchProtection => "分支保护阻止",
            Self::RequiredChecks => "必需检查未通过",
            Self::Conflict => "合并冲突/不可合并",
            Self::Validation => "请求校验失败",
            Self::RateLimited => "速率限制",
            Self::Network => "网络错误",
            Self::Other => "GitHub API 错误",
        }
    }
}

/// 将底层 [`GitHubError`] 分类为 PR 操作错误类别。
pub fn classify_pr_error(err: &GitHubError) -> PrErrorKind {
    match err {
        GitHubError::AuthExpired => PrErrorKind::AuthExpired,
        GitHubError::RateLimited { .. } => PrErrorKind::RateLimited,
        GitHubError::Network(_) => PrErrorKind::Network,
        GitHubError::Http { status, message } => classify_http_status(*status, message),
        _ => PrErrorKind::Other,
    }
}

fn classify_http_status(status: u16, message: &str) -> PrErrorKind {
    let lower = message.to_ascii_lowercase();
    match status {
        401 => PrErrorKind::AuthExpired,
        403 => PrErrorKind::PermissionDenied,
        404 => PrErrorKind::NotFound,
        429 => PrErrorKind::RateLimited,
        405 | 409 | 422 => {
            if lower.contains("already merged") {
                PrErrorKind::AlreadyMerged
            } else if lower.contains("required status check")
                || lower.contains("required check")
                || lower.contains("checks must pass")
                || lower.contains("status checks")
            {
                PrErrorKind::RequiredChecks
            } else if lower.contains("branch protection")
                || lower.contains("protected branch")
                || lower.contains("approving review")
                || lower.contains("review is required")
                || lower.contains("reviews are required")
                || lower.contains("required reviewers")
            {
                PrErrorKind::BranchProtection
            } else if lower.contains("merge conflict")
                || lower.contains("not mergeable")
                || lower.contains("head branch was modified")
                || lower.contains("base branch was modified")
                || lower.contains("conflict")
            {
                PrErrorKind::Conflict
            } else if lower.contains("validation failed")
                || lower.contains("can not approve your own")
                || lower.contains("cannot approve your own")
                || lower.contains("unprocessable")
                || status == 422
            {
                PrErrorKind::Validation
            } else {
                PrErrorKind::Other
            }
        }
        _ => PrErrorKind::Other,
    }
}

/// 生成面向用户的中文错误描述（不含 token；保留 GitHub 原始消息便于排查）。
pub fn describe_pr_error(err: &GitHubError) -> String {
    let kind = classify_pr_error(err);
    let hint = match kind {
        PrErrorKind::AuthExpired => "认证失效或 token 无效，请到 Preferences → Accounts 重新连接",
        PrErrorKind::PermissionDenied => "权限不足：当前账号无权执行该操作",
        PrErrorKind::NotFound => "PR 不存在或无权访问",
        PrErrorKind::AlreadyMerged => "PR 已经合并，无法重复操作",
        PrErrorKind::BranchProtection => "分支保护规则阻止了合并（需要审核/受保护分支，未绕过）",
        PrErrorKind::RequiredChecks => "必需的状态检查（required checks）未通过，未绕过",
        PrErrorKind::Conflict => "PR 当前不可合并（存在冲突、head/base 已变更或为草稿）",
        PrErrorKind::Validation => "请求校验失败",
        PrErrorKind::RateLimited => "GitHub API 速率限制，请稍后重试",
        PrErrorKind::Network => "网络请求失败",
        PrErrorKind::Other => "GitHub API 返回错误",
    };
    match err {
        GitHubError::Http { status, message } if !message.is_empty() => {
            format!("{hint}（HTTP {status}: {message}）")
        }
        GitHubError::RateLimited { .. } => format!("{hint}：{err}"),
        _ => format!("{hint}：{err}"),
    }
}

/// 百分号编码单个 URL 路径段（分支名中的 `/` 等）。
fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl GitHubClient {
    /// 创建 PR：`POST /repos/{owner}/{repo}/pulls`。
    pub fn create_pull_request(
        &self,
        owner: &str,
        repo: &str,
        request: &CreatePullRequest,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.post_json(&format!("/repos/{owner}/{repo}/pulls"), request)
    }

    /// 普通评论：`POST /repos/{owner}/{repo}/issues/{number}/comments`。
    pub fn create_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        body: &str,
    ) -> Result<IssueComment, GitHubError> {
        #[derive(Serialize)]
        struct Payload<'a> {
            body: &'a str,
        }
        self.post_json(
            &format!("/repos/{owner}/{repo}/issues/{number}/comments"),
            &Payload { body },
        )
    }

    /// 创建审核：`POST /repos/{owner}/{repo}/pulls/{number}/reviews`。
    pub fn create_review(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        request: &CreateReviewRequest,
    ) -> Result<ReviewResponse, GitHubError> {
        self.post_json(
            &format!("/repos/{owner}/{repo}/pulls/{number}/reviews"),
            request,
        )
    }

    /// 行内评论：`POST /repos/{owner}/{repo}/pulls/{number}/comments`。
    pub fn create_review_comment(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        request: &InlineCommentRequest,
    ) -> Result<ReviewComment, GitHubError> {
        self.post_json(
            &format!("/repos/{owner}/{repo}/pulls/{number}/comments"),
            request,
        )
    }

    /// 更新 PR 元数据：按字段路由到 pull / issue / requested_reviewers 端点，
    /// 全部完成后重新 GET 详情返回最新状态（缓存已在写操作中清空）。
    pub fn update_pull_request_metadata(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        request: &UpdatePullRequestMetadata,
    ) -> Result<PullRequestDetail, GitHubError> {
        if request.title.is_some() || request.body.is_some() || request.base.is_some() {
            let patch = PullPatch {
                title: request.title.as_deref(),
                body: request.body.as_deref(),
                base: request.base.as_deref(),
            };
            let _: serde_json::Value =
                self.patch_json(&format!("/repos/{owner}/{repo}/pulls/{number}"), &patch)?;
        }
        if request.assignees.is_some()
            || request.labels.is_some()
            || request.milestone.is_some()
            || request.clear_milestone
        {
            let assignees = request.assignees.as_deref();
            let labels = request.labels.as_deref();
            let milestone = if request.clear_milestone {
                Some(None)
            } else {
                request.milestone.map(Some)
            };
            let patch = IssuePatch {
                assignees,
                labels,
                milestone,
            };
            let _: serde_json::Value =
                self.patch_json(&format!("/repos/{owner}/{repo}/issues/{number}"), &patch)?;
        }
        if let Some(reviewers) = &request.reviewers {
            let current = self.get_pull_request(owner, repo, number)?;
            let current_logins: Vec<String> = current
                .requested_reviewers
                .iter()
                .map(|user| user.login.clone())
                .collect();
            let to_add: Vec<String> = reviewers
                .iter()
                .filter(|login| {
                    !current_logins
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(login))
                })
                .cloned()
                .collect();
            let to_remove: Vec<String> = current_logins
                .iter()
                .filter(|existing| {
                    !reviewers
                        .iter()
                        .any(|login| login.eq_ignore_ascii_case(existing))
                })
                .cloned()
                .collect();
            let empty_teams: Vec<String> = Vec::new();
            if !to_add.is_empty() {
                let payload = ReviewersPayload {
                    reviewers: &to_add,
                    team_reviewers: &empty_teams,
                };
                let _: serde_json::Value = self.post_json(
                    &format!("/repos/{owner}/{repo}/pulls/{number}/requested_reviewers"),
                    &payload,
                )?;
            }
            if !to_remove.is_empty() {
                let payload = ReviewersPayload {
                    reviewers: &to_remove,
                    team_reviewers: &empty_teams,
                };
                let _: serde_json::Value = self.delete_json(
                    &format!("/repos/{owner}/{repo}/pulls/{number}/requested_reviewers"),
                    &payload,
                )?;
            }
        }
        self.get_pull_request(owner, repo, number)
    }

    /// 合并 PR：`PUT /repos/{owner}/{repo}/pulls/{number}/merge`。
    /// 不绕过分支保护 / 必需 checks：服务端拒绝时原样返回分类错误。
    pub fn merge_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        request: &MergePullRequest,
    ) -> Result<MergeResult, GitHubError> {
        self.put_json(
            &format!("/repos/{owner}/{repo}/pulls/{number}/merge"),
            request,
        )
    }

    /// 关闭 PR：`PATCH /repos/{owner}/{repo}/pulls/{number}` `{state:"closed"}`。
    pub fn close_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.set_pull_request_state(owner, repo, number, "closed")
    }

    /// 重新打开 PR：`PATCH .../pulls/{number}` `{state:"open"}`。
    pub fn reopen_pull_request(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.set_pull_request_state(owner, repo, number, "open")
    }

    fn set_pull_request_state(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        state: &str,
    ) -> Result<PullRequestDetail, GitHubError> {
        #[derive(Serialize)]
        struct Payload<'a> {
            state: &'a str,
        }
        self.patch_json(
            &format!("/repos/{owner}/{repo}/pulls/{number}"),
            &Payload { state },
        )
    }

    /// 删除远程分支：`DELETE /repos/{owner}/{repo}/git/refs/heads/{branch}`。
    pub fn delete_branch(&self, owner: &str, repo: &str, branch: &str) -> Result<(), GitHubError> {
        let encoded = encode_path_segment(branch);
        self.delete_empty(&format!("/repos/{owner}/{repo}/git/refs/heads/{encoded}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestion_block_has_exact_fence_syntax() {
        assert_eq!(
            suggestion_block("let x = 1;\nlet y = 2;"),
            "```suggestion\nlet x = 1;\nlet y = 2;\n```"
        );
        assert_eq!(
            suggestion_block("let x = 1;\n"),
            "```suggestion\nlet x = 1;\n```"
        );
        assert_eq!(
            comment_with_suggestion("fix this", "let x = 1;"),
            "fix this\n\n```suggestion\nlet x = 1;\n```"
        );
        assert_eq!(
            comment_with_suggestion("  ", "let x = 1;"),
            "```suggestion\nlet x = 1;\n```"
        );
    }

    #[test]
    fn request_bodies_serialize_with_expected_shape() {
        let create = CreatePullRequest::new("Title", "feature/x", "main")
            .body("Body")
            .draft(true);
        let value = serde_json::to_value(&create).unwrap();
        assert_eq!(value["title"], "Title");
        assert_eq!(value["head"], "feature/x");
        assert_eq!(value["base"], "main");
        assert_eq!(value["body"], "Body");
        assert_eq!(value["draft"], true);

        let review = CreateReviewRequest::new(ReviewEvent::RequestChanges)
            .body("please fix")
            .comment(ReviewCommentInput::new(
                "src/lib.rs",
                12,
                CommentSide::Right,
                "nit",
            ));
        let value = serde_json::to_value(&review).unwrap();
        assert_eq!(value["event"], "REQUEST_CHANGES");
        assert_eq!(value["body"], "please fix");
        assert_eq!(value["comments"][0]["path"], "src/lib.rs");
        assert_eq!(value["comments"][0]["line"], 12);
        assert_eq!(value["comments"][0]["side"], "RIGHT");

        let merge = MergePullRequest {
            merge_method: MergeMethod::Squash,
            commit_title: Some("t".into()),
            commit_message: None,
            sha: None,
        };
        let value = serde_json::to_value(&merge).unwrap();
        assert_eq!(value["merge_method"], "squash");
        assert_eq!(value["commit_title"], "t");
        assert!(value.get("commit_message").is_none());
    }

    #[test]
    fn error_classification_covers_error_branches() {
        let http = |status: u16, message: &str| GitHubError::Http {
            status,
            message: message.to_string(),
        };
        assert_eq!(
            classify_pr_error(&GitHubError::AuthExpired),
            PrErrorKind::AuthExpired
        );
        assert_eq!(
            classify_pr_error(&GitHubError::RateLimited { reset_at: None }),
            PrErrorKind::RateLimited
        );
        assert_eq!(
            classify_pr_error(&http(403, "Must have write access")),
            PrErrorKind::PermissionDenied
        );
        assert_eq!(
            classify_pr_error(&http(404, "Not Found")),
            PrErrorKind::NotFound
        );
        assert_eq!(
            classify_pr_error(&http(
                405,
                "Required status checks must pass before merging"
            )),
            PrErrorKind::RequiredChecks
        );
        assert_eq!(
            classify_pr_error(&http(
                405,
                "At least 1 approving review is required by reviewers with write access."
            )),
            PrErrorKind::BranchProtection
        );
        assert_eq!(
            classify_pr_error(&http(
                409,
                "Head branch was modified. Review and try the merge again."
            )),
            PrErrorKind::Conflict
        );
        assert_eq!(
            classify_pr_error(&http(405, "Pull Request is not mergeable")),
            PrErrorKind::Conflict
        );
        assert_eq!(
            classify_pr_error(&http(
                422,
                "Validation Failed: can not approve your own pull request"
            )),
            PrErrorKind::Validation
        );
        assert_eq!(
            classify_pr_error(&http(405, "Pull request already merged")),
            PrErrorKind::AlreadyMerged
        );
        assert_eq!(
            classify_pr_error(&http(422, "Pull Request already merged")),
            PrErrorKind::AlreadyMerged
        );
        let described = describe_pr_error(&http(405, "Required status checks must pass"));
        assert!(described.contains("required checks"), "{described}");
        assert!(!described.contains("ghp_"), "{described}");
    }

    #[test]
    fn branch_segment_encoding_escapes_slashes_and_spaces() {
        assert_eq!(encode_path_segment("feature/x y"), "feature%2Fx%20y");
        assert_eq!(encode_path_segment("pr-12"), "pr-12");
    }
}
