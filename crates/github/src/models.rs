//! 基础模型（供 #66 PR 面板 / checks / checkout / #105 签名验证使用）+
//! mock 响应解析测试。

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// 已认证用户（`GET /user`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct User {
    pub id: u64,
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub email: Option<String>,
    pub html_url: Option<String>,
}

/// `GET /user` 的返回类型别名。
pub type AuthenticatedUser = User;

/// `GET /user/gpg_keys` 返回的 GPG 公钥（`POST` 创建成功也返回同一模型）。
///
/// 这里只保存公钥元数据 / ASCII-armored 公钥文本，不含任何私钥或 token。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GpgKey {
    pub id: u64,
    /// 长 key id（16 位十六进制）。
    pub key_id: String,
    /// 主密钥完整指纹。
    pub fingerprint: String,
    pub name: Option<String>,
    /// 所有 UID 邮箱（REST 返回 `{email, verified}` 对象，这里归一化为字符串）。
    #[serde(default, deserialize_with = "deserialize_gpg_emails")]
    pub emails: Vec<String>,
    /// ASCII-armored 公钥（若服务端返回 `raw_key`）。
    pub raw_key: Option<String>,
    pub created_at: Option<String>,
    pub expires_at: Option<String>,
    pub revoked: bool,
    pub can_sign: bool,
}

impl GpgKey {
    /// 该 GPG key 是否匹配给定指纹或长 key id（忽略大小写与常见分隔）。
    pub fn matches_fingerprint_or_id(&self, value: &str) -> bool {
        let needle = normalize_key_identifier(value);
        if needle.is_empty() {
            return false;
        }
        let fingerprint = normalize_key_identifier(&self.fingerprint);
        let key_id = normalize_key_identifier(&self.key_id);
        (!fingerprint.is_empty() && fingerprint == needle)
            || (!key_id.is_empty() && key_id == needle)
            || (!fingerprint.is_empty() && needle.len() >= 16 && fingerprint.ends_with(&needle))
    }
}

fn normalize_key_identifier(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn deserialize_gpg_emails<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum EmailEntry {
        Text(String),
        Object {
            #[serde(default)]
            email: String,
        },
    }

    let entries = Vec::<EmailEntry>::deserialize(deserializer)?;
    Ok(entries
        .into_iter()
        .map(|entry| match entry {
            EmailEntry::Text(email) => email,
            EmailEntry::Object { email } => email,
        })
        .map(|email| email.trim().to_string())
        .filter(|email| !email.is_empty())
        .collect())
}

/// `GET /user/ssh_signing_keys` 返回的 SSH 签名公钥。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SshSigningKey {
    pub id: u64,
    /// 完整公钥行（`ssh-ed25519 AAAA... comment`）。
    pub key: String,
    pub title: Option<String>,
    /// 可选指纹（部分响应 / GHE 版本会返回；缺失时调用方按 key blob 比对）。
    pub fingerprint: Option<String>,
    pub created_at: Option<String>,
    pub expires_at: Option<String>,
}

impl SshSigningKey {
    /// 去掉注释后的 `<key-type> <base64>` 部分（用于与本地公钥比对）。
    pub fn key_blob(&self) -> String {
        ssh_key_blob(&self.key)
    }
}

/// 提取 SSH 公钥的 `<key-type> <base64>` 部分（忽略尾随注释）。
pub fn ssh_key_blob(raw: &str) -> String {
    let mut parts = raw.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(key_type), Some(key_data)) => format!("{key_type} {key_data}"),
        _ => raw.trim().to_string(),
    }
}

/// `GET /repos/{owner}/{repo}/commits/{ref}` 的 `commit.verification` 字段。
///
/// **只信 GitHub API 返回**：`verified` 为 `true` 才表示 GitHub 已验证；本
/// 模型不会在本地伪造 Verified。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CommitVerification {
    pub verified: bool,
    /// 未验证原因，例如 `unverified_email` / `no_user` / `unknown_key` /
    /// `bad_email` / `bad_signature` / `expired_key` / `revoked_key`。
    pub reason: Option<String>,
    pub verified_at: Option<String>,
    pub signature: Option<String>,
    pub payload: Option<String>,
}

/// PR 列表查询状态（`GET /repos/{owner}/{repo}/pulls?state=`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Closed,
    All,
}

impl PrState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

/// PR 的 head/base 分支引用（REST 的 `head` / `base` 对象子集）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BranchRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub label: Option<String>,
    /// head/base 所属仓库（fork PR 匹配需要 head repo 的 `full_name`）。
    pub repo: Option<RepositoryRef>,
}

/// PR head/base 引用的仓库子集（REST 的 `head.repo` / `base.repo`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RepositoryRef {
    pub id: Option<u64>,
    pub name: String,
    pub full_name: String,
    pub owner: Option<User>,
    pub html_url: Option<String>,
    pub clone_url: Option<String>,
    pub ssh_url: Option<String>,
    pub fork: bool,
}

/// PR 标签。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Label {
    pub id: Option<u64>,
    pub name: String,
    pub color: Option<String>,
    pub description: Option<String>,
}

/// PR 里程碑。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Milestone {
    pub id: Option<u64>,
    pub number: Option<u64>,
    pub title: String,
    pub state: Option<String>,
}

/// PR 列表项 / 详情公共字段（最小集；详情额外字段见 [`PullRequestDetail`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    /// `open` / `closed`（是否合入看 [`PullRequest::is_merged`]）。
    pub state: String,
    pub draft: bool,
    pub merged: bool,
    pub merged_at: Option<String>,
    pub user: Option<User>,
    pub head: Option<BranchRef>,
    pub base: Option<BranchRef>,
    pub html_url: String,
    pub body: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub labels: Vec<Label>,
    /// issue 评论数（REST 单条 PR 返回；列表经 GraphQL 填充）。
    pub comments: u64,
    /// review 评论数（REST 单条 PR 返回）。
    pub review_comments: u64,
}

impl PullRequest {
    /// 已合入（REST 的 `merged` 布尔或非空 `merged_at`）。
    pub fn is_merged(&self) -> bool {
        self.merged || self.merged_at.is_some()
    }
}

/// PR 详情（REST 单条 PR 的额外字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PullRequestDetail {
    #[serde(flatten)]
    pub pull: PullRequest,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub changed_files: Option<u64>,
    pub mergeable: Option<bool>,
    pub mergeable_state: Option<String>,
    pub requested_reviewers: Vec<User>,
    pub assignees: Vec<User>,
    pub milestone: Option<Milestone>,
}

/// PR 列表过滤（#66：open / draft / merged / closed）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PrFilter {
    /// 所有 open PR（含 draft）。
    #[default]
    Open,
    /// 仅 open 且 draft 的 PR。
    Draft,
    /// 已合并 PR（GraphQL state=MERGED；REST `merged=true`）。
    Merged,
    /// 已关闭但未合并 PR。
    Closed,
}

impl PrFilter {
    pub const ALL: [PrFilter; 4] = [Self::Open, Self::Draft, Self::Merged, Self::Closed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    /// 服务端 GraphQL `states` 参数（Draft 属于 OPEN 的子集，拉取后本地过滤）。
    pub fn graphql_states(self) -> &'static [&'static str] {
        match self {
            Self::Open | Self::Draft => &["OPEN"],
            Self::Merged => &["MERGED"],
            Self::Closed => &["CLOSED"],
        }
    }

    /// 客户端过滤（与 GraphQL 结果组合后保持语义一致）。
    pub fn matches(self, pr: &PullRequest) -> bool {
        match self {
            Self::Open => pr.state.eq_ignore_ascii_case("open"),
            Self::Draft => pr.state.eq_ignore_ascii_case("open") && pr.draft,
            Self::Merged => pr.is_merged(),
            Self::Closed => pr.state.eq_ignore_ascii_case("closed") && !pr.is_merged(),
        }
    }
}

/// 单个 PR 文件（`GET /repos/{owner}/{repo}/pulls/{number}/files`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PullRequestFile {
    pub filename: String,
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    pub changes: u32,
    pub patch: Option<String>,
    pub previous_filename: Option<String>,
    pub sha: Option<String>,
    pub blob_url: Option<String>,
    pub raw_url: Option<String>,
}

/// PR 文件列表结果（分页拉取 + 是否被页数上限截断）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PullRequestFiles {
    pub files: Vec<PullRequestFile>,
    /// true = 达到页数上限后仍有下一页（文件列表不完整）。
    pub truncated: bool,
}

/// Checks 状态（passed / pending / failing 的统一分类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CheckState {
    Success,
    Failure,
    /// queued / in_progress，或没有 checks 时的等待状态。
    #[default]
    Pending,
    Expected,
    Error,
    Neutral,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    Stale,
    StartupFailure,
    Unknown,
}

impl CheckState {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "success" | "passed" => Self::Success,
            "failure" | "failed" => Self::Failure,
            "pending" | "queued" | "in_progress" => Self::Pending,
            "expected" => Self::Expected,
            "error" => Self::Error,
            "neutral" => Self::Neutral,
            "cancelled" | "canceled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            "timed_out" => Self::TimedOut,
            "action_required" => Self::ActionRequired,
            "stale" => Self::Stale,
            "startup_failure" => Self::StartupFailure,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Pending => "pending",
            Self::Expected => "expected",
            Self::Error => "error",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
            Self::ActionRequired => "action_required",
            Self::Stale => "stale",
            Self::StartupFailure => "startup_failure",
            Self::Unknown => "unknown",
        }
    }

    /// 是否属于失败类（失败 / 超时 / 取消 / 需人工处理 / 错误 / 启动失败）。
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Self::Failure
                | Self::Error
                | Self::Cancelled
                | Self::TimedOut
                | Self::ActionRequired
                | Self::StartupFailure
        )
    }

    /// 是否仍在等待（pending / expected）。
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending | Self::Expected)
    }
}

impl Serialize for CheckState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CheckState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// 单条 check run（`GET /repos/{owner}/{repo}/commits/{ref}/check-runs`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CheckRun {
    pub id: Option<u64>,
    pub name: String,
    /// `queued` / `in_progress` / `completed`。
    pub status: String,
    /// `success` / `failure` / `neutral` / `cancelled` / `skipped` /
    /// `timed_out` / `action_required` / `stale` / `startup_failure`。
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
    pub html_url: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

impl CheckRun {
    /// 归一化状态：未完成 → Pending；完成后按 conclusion 分类。
    pub fn state(&self) -> CheckState {
        if !self.status.eq_ignore_ascii_case("completed") {
            return CheckState::Pending;
        }
        match self.conclusion.as_deref() {
            Some(conclusion) => CheckState::parse(conclusion),
            None => CheckState::Unknown,
        }
    }
}

/// check-runs REST 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CheckRunsResponse {
    pub total_count: u64,
    pub check_runs: Vec<CheckRun>,
}

/// commit status 中的单条（`/commits/{ref}/status` 的 `statuses[]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CommitStatus {
    pub context: String,
    pub state: CheckState,
    pub description: Option<String>,
    pub target_url: Option<String>,
}

/// combined status REST 响应（`/commits/{ref}/status`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CombinedStatusResponse {
    pub state: CheckState,
    pub total_count: u64,
    pub statuses: Vec<CommitStatus>,
}

/// PR checks 聚合状态（passed / failing / pending 计数 + 原始 check runs）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CheckStatus {
    pub state: CheckState,
    pub total: usize,
    pub passed: usize,
    pub failing: usize,
    pub pending: usize,
    pub check_runs: Vec<CheckRun>,
}

impl CheckStatus {
    /// 从 check-runs 列表聚合（空列表 → Pending，total=0）。
    pub fn from_check_runs(check_runs: Vec<CheckRun>) -> Self {
        let mut passed = 0usize;
        let mut failing = 0usize;
        let mut pending = 0usize;
        for run in &check_runs {
            let state = run.state();
            if state.is_failure() {
                failing += 1;
            } else if state.is_pending() || state == CheckState::Unknown {
                pending += 1;
            } else {
                passed += 1;
            }
        }
        let state = if failing > 0 {
            CheckState::Failure
        } else if pending > 0 || check_runs.is_empty() {
            CheckState::Pending
        } else {
            CheckState::Success
        };
        Self {
            state,
            total: check_runs.len(),
            passed,
            failing,
            pending,
            check_runs,
        }
    }

    pub fn from_check_runs_response(response: CheckRunsResponse) -> Self {
        Self::from_check_runs(response.check_runs)
    }

    /// 从 combined status 聚合：每条 status 归一化为一个已完成 CheckRun。
    pub fn from_combined_status(response: CombinedStatusResponse) -> Self {
        if response.statuses.is_empty() {
            return Self {
                state: response.state,
                ..Self::default()
            };
        }
        let runs = response
            .statuses
            .into_iter()
            .map(|status| CheckRun {
                id: None,
                name: status.context,
                status: "completed".to_string(),
                conclusion: Some(status.state.as_str().to_string()),
                details_url: status.target_url,
                html_url: None,
                started_at: None,
                completed_at: None,
            })
            .collect();
        Self::from_check_runs(runs)
    }

    /// 合并 check-runs 与 commit statuses 两组结果。
    pub fn combine(self, other: Self) -> Self {
        let mut runs = self.check_runs;
        runs.extend(other.check_runs);
        let mut merged = Self::from_check_runs(runs);
        // 两组都为空时保留各组的原始状态优先级（失败 > pending > success）。
        if merged.check_runs.is_empty() {
            merged.state = merge_states(self.state, other.state);
        }
        merged
    }

    pub fn is_success(&self) -> bool {
        self.state == CheckState::Success
    }

    pub fn is_failure(&self) -> bool {
        self.state.is_failure() || self.state == CheckState::Failure
    }

    pub fn is_pending(&self) -> bool {
        self.state.is_pending()
    }
}

fn merge_states(a: CheckState, b: CheckState) -> CheckState {
    if a.is_failure() || b.is_failure() {
        CheckState::Failure
    } else if a.is_pending() || b.is_pending() {
        CheckState::Pending
    } else if a == CheckState::Success || b == CheckState::Success {
        CheckState::Success
    } else {
        CheckState::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_status_aggregates_failing_pending_passed() {
        let runs: Vec<CheckRun> = serde_json::from_str(
            r#"[
                {"name":"build","status":"completed","conclusion":"success"},
                {"name":"test","status":"in_progress","conclusion":null},
                {"name":"lint","status":"completed","conclusion":"failure"}
            ]"#,
        )
        .unwrap();
        let status = CheckStatus::from_check_runs(runs);
        assert_eq!(status.state, CheckState::Failure);
        assert_eq!(
            (status.total, status.passed, status.failing, status.pending),
            (3, 1, 1, 1)
        );
        assert!(status.is_failure());

        let only_pending: Vec<CheckRun> =
            serde_json::from_str(r#"[{"name":"ci","status":"queued"}]"#).unwrap();
        let pending = CheckStatus::from_check_runs(only_pending);
        assert_eq!(pending.state, CheckState::Pending);
        assert!(pending.is_pending());

        let all_ok: Vec<CheckRun> = serde_json::from_str(
            r#"[{"name":"a","status":"completed","conclusion":"success"},{"name":"b","status":"completed","conclusion":"neutral"}]"#,
        )
        .unwrap();
        let ok = CheckStatus::from_check_runs(all_ok);
        assert_eq!(ok.state, CheckState::Success);
        assert!(ok.is_success());

        let empty = CheckStatus::from_check_runs(vec![]);
        assert_eq!((empty.state, empty.total), (CheckState::Pending, 0));
    }

    #[test]
    fn check_state_parses_unknown_and_snake_case() {
        assert_eq!(CheckState::parse("timed_out"), CheckState::TimedOut);
        assert_eq!(
            CheckState::parse("ACTION_REQUIRED"),
            CheckState::ActionRequired
        );
        assert_eq!(
            CheckState::parse("startup_failure"),
            CheckState::StartupFailure
        );
        assert_eq!(CheckState::parse("something_new"), CheckState::Unknown);
        assert_eq!(
            serde_json::from_str::<CheckState>("\"success\"").unwrap(),
            CheckState::Success
        );
    }
}
