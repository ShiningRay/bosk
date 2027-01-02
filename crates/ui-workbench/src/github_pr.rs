//! GitHub PR 面板核心（issue #66 只读基础 + issue #67 操作）。
//!
//! # 范围（只读，无任何写操作）
//! - 仓库定位：从当前仓库 `git remote -v` 解析 GitHub.com / GHE remote 的
//!   `owner/repo`（无 GitHub remote 优雅提示）；
//! - 账号：从 OS keychain 读取 `bosk.github` / account=host 的 token（与
//!   Preferences → Accounts 同一存储；未连接时提示去连接），token 只进
//!   `Authorization: Bearer` 请求头，绝不进日志 / 错误文本；
//! - PR 列表：GraphQL 按状态过滤（open / draft / merged / closed），含作者、
//!   评论数、更新时间、状态图标；后台线程加载（不阻塞 UI）；自动刷新限频 +
//!   手动刷新；
//! - 分支 ↔ PR 关联：GraphQL `headRefName` 查询 + head repo 精确匹配当前本地
//!   仓库（fork PR 用 head repo `full_name` 匹配，支持 fork 工作副本与 base
//!   仓库的 fork PR 区分）；
//! - PR 详情（只读元数据）+ checks（check-runs + combined status 合并）+
//!   PR diff（REST files/patch → 合成 unified diff → reusable
//!   [`crate::diff_view::ParsedPatch`]；大 patch / 文件数分页上限降级）。
//! - PR 操作（#67）：`PrApi` 写方法 + Hub 后台执行与结果报告（创建 / 评论 /
//!   审核 / 行内评论 + suggestion / 元数据 / 合并三策略 + 删分支 / 关闭）
//!   以及 checkout / worktree（见 [`crate::pr_ops`]）。写操作只由 UI 显式
//!   确认调用，成功后自动刷新列表 / 详情 / checks / diff。
//!
//! # 并发模型
//! 所有网络 / git 读取都在独立后台线程执行，结果写回 [`PrShared`] 并递增
//! revision；UI 泵轮询 [`PrHub::snapshot`]，有变化才 `cx.notify()`（与
//! StatusHub 同一纪律，0 主线程 IO）。generation 令牌保证切换 PR / 过滤器后
//! 旧结果不覆盖新状态。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use git_engine::{GitEngine, RefKind};
use github::{
    BranchCleanupItem, BranchRef, CheckState, CheckStatus, CreatePullRequest, CreateReviewRequest,
    GitHubClient, GitHubError, GitHubHost, InlineCommentRequest, IssueComment, LocalBranchInfo,
    MergePullRequest, MergeResult, NotificationDetector, NotificationEvent, PrErrorKind,
    PrWatchState, PullRequest, PullRequestDetail, PullRequestFile, PullRequestFiles, RerunMode,
    RerunRequest, ReviewComment, ReviewResponse, SecretToken, TokenStore,
    UpdatePullRequestMetadata, build_branch_cleanup, classify_pr_error, confirm_branch_delete_args,
    describe_pr_error, plan_check_rerun,
};
use task_scheduler::CancelToken;

use crate::diff_view::{ParsedPatch, run_git_bounded};
use crate::pr_ops::{PrCheckoutOptions, PrCheckoutOutcome, perform_pr_checkout};

pub use github::PrFilter;

/// 自动刷新间隔（限频：默认 60s；手动刷新按钮不受此限制）。
pub const PR_AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
/// 通知轮询默认间隔（限频：20s；手动「刷新通知」不受此限制）。
pub const NOTIFICATION_POLL_INTERVAL: Duration = Duration::from_secs(20);
/// 每仓库保留的通知事件上限（超出丢弃最旧，避免无限增长）。
pub const NOTIFICATION_MAX_EVENTS: usize = 100;
/// PR diff 合成 patch 总量上限（4 MiB；超出降级为仅前 N 个文件 patch）。
pub const PR_DIFF_MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;
/// PR 文件列表最多翻页数（GitHub REST per_page=100，上限 500 个文件）。
pub const PR_FILES_MAX_PAGES: usize = github::PR_FILES_MAX_PAGES;
/// `git remote -v` 读取预算。
const GIT_REMOTES_BUDGET: Duration = Duration::from_secs(5);
const GIT_REMOTES_MAX_BYTES: u64 = 1024 * 1024;
/// 分支清理的 git 子进程预算（读取分支列表 / 删除本地分支）。
const BRANCH_CLEANUP_GIT_BUDGET: Duration = Duration::from_secs(10);
const BRANCH_CLEANUP_GIT_MAX_BYTES: u64 = 2 * 1024 * 1024;

// ---------------------------------------------------------------------------
// remote URL 解析 + 仓库定位
// ---------------------------------------------------------------------------

/// 解析出的 GitHub 仓库定位（host + owner/repo）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRemote {
    pub host: GitHubHost,
    pub owner: String,
    pub repo: String,
}

impl GitHubRemote {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// `git remote -v` 的一行（name + url）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRemoteEntry {
    pub name: String,
    pub url: String,
}

/// 当前仓库的 PR 数据源定位：查询目标（base/upstream）+ 本地所有 GitHub
/// remote 的 full_name（fork 工作副本匹配 head repo 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedRepo {
    pub target: GitHubRemote,
    pub remote_name: String,
    /// 当前仓库所有 GitHub remote 的 `owner/repo`（保留原始大小写；比较
    /// 大小写不敏感）。
    pub local_full_names: Vec<String>,
    /// 所有可用 GitHub remote（展示/诊断用）。
    pub remotes: Vec<(String, GitHubRemote)>,
}

fn normalize_host_input(raw: &str) -> String {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    raw.trim_end_matches('/').to_ascii_lowercase()
}

fn strip_default_port(host: &str) -> &str {
    host.strip_suffix(":443")
        .or_else(|| host.strip_suffix(":22"))
        .unwrap_or(host)
}

fn qualify_host(host: &str, configured_host: Option<&str>) -> Option<GitHubHost> {
    if matches!(host, "github.com" | "www.github.com" | "api.github.com") {
        return Some(GitHubHost::github_com());
    }
    if let Some(configured) = configured_host {
        let configured = normalize_host_input(configured);
        if !configured.is_empty() && configured == host {
            return GitHubHost::parse(host).ok();
        }
    }
    // 未配置 host 时的 GHE 启发式：`ghe.*` / `*.ghe.*` / 主机名含 github
    // （例如 github.company.com、ghe.example.com）；其它主机（gitlab 等）忽略。
    let looks_like_ghe =
        host.starts_with("ghe.") || host.contains(".ghe.") || host.contains("github");
    if looks_like_ghe {
        return GitHubHost::parse(host).ok();
    }
    None
}

/// 解析 Git remote URL 为 GitHub 仓库（支持 https/ssh/git 协议与
/// `git@host:owner/repo.git` scp 形式；支持 github.com 与 GHE host）。
pub fn parse_github_remote_url(raw: &str, configured_host: Option<&str>) -> Option<GitHubRemote> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with("file://") {
        return None;
    }
    // 本地路径（POSIX / Windows 盘符 / 相对路径）。
    if raw.starts_with('/') || raw.starts_with('.') || raw.starts_with('\\') {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let (host_part, path_part) = if let Some(scheme_end) = raw.find("://") {
        let rest = &raw[scheme_end + 3..];
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next().unwrap_or(authority);
        (strip_default_port(host).to_string(), path.to_string())
    } else if let Some((before, after)) = raw.split_once(':') {
        // scp-like：`[user@]host:owner/repo.git`；排除带 `://` 的已处理。
        let host = before.rsplit('@').next().unwrap_or(before);
        if host.is_empty() || host.contains('/') {
            return None;
        }
        (host.to_string(), after.trim_start_matches('/').to_string())
    } else {
        return None;
    };
    let host_lower = strip_default_port(&host_part.to_ascii_lowercase()).to_string();
    let host = qualify_host(&host_lower, configured_host)?;
    let path = path_part
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let owner = segments.next()?.to_string();
    let repo = segments.next()?.to_string();
    if owner.contains(char::is_whitespace) || repo.contains(char::is_whitespace) {
        return None;
    }
    Some(GitHubRemote { host, owner, repo })
}

/// 解析 `git remote -v` 输出（只取 fetch URL；无 `(fetch)` 标记时按行首去重）。
pub fn parse_git_remote_output(output: &str) -> Vec<GitRemoteEntry> {
    let has_markers = output.contains("(fetch)") || output.contains("(push)");
    let mut seen = Vec::new();
    let mut entries = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if has_markers && line.contains("(push)") {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(url) = parts.next() else {
            continue;
        };
        if seen.iter().any(|existing| existing == name) {
            continue;
        }
        seen.push(name.to_string());
        entries.push(GitRemoteEntry {
            name: name.to_string(),
            url: url.to_string(),
        });
    }
    entries
}

/// 选出 PR 查询目标仓库与本地仓库身份集合。
///
/// 选择策略：`upstream`（fork 工作副本的 base 仓库）优先，其次 `origin`，
/// 再按 remote 名排序取第一个 GitHub remote。
pub fn select_pr_repo(
    entries: &[GitRemoteEntry],
    configured_host: Option<&str>,
) -> Option<DetectedRepo> {
    let mut parsed: Vec<(String, GitHubRemote)> = Vec::new();
    for entry in entries {
        let Some(remote) = parse_github_remote_url(&entry.url, configured_host) else {
            continue;
        };
        if parsed.iter().any(|(name, existing)| {
            name == &entry.name
                || existing
                    .full_name()
                    .eq_ignore_ascii_case(&remote.full_name())
        }) {
            continue;
        }
        parsed.push((entry.name.clone(), remote));
    }
    if parsed.is_empty() {
        return None;
    }
    let mut local_full_names: Vec<String> = Vec::new();
    for (_, remote) in &parsed {
        let full = remote.full_name();
        if !local_full_names
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&full))
        {
            local_full_names.push(full);
        }
    }
    let pick = parsed
        .iter()
        .find(|(name, _)| name == "upstream")
        .or_else(|| parsed.iter().find(|(name, _)| name == "origin"))
        .or_else(|| parsed.iter().min_by(|a, b| a.0.cmp(&b.0)));
    let (remote_name, target) = pick?.clone();
    Some(DetectedRepo {
        target,
        remote_name,
        local_full_names,
        remotes: parsed,
    })
}

/// 读取仓库 `git remote -v`（有界子进程，后台线程调用）。
pub fn read_git_remotes(repo_path: &Path) -> Result<String, String> {
    let token = CancelToken::new();
    let (out, truncated) = run_git_bounded(
        repo_path,
        &["remote", "-v"],
        &token,
        GIT_REMOTES_BUDGET,
        GIT_REMOTES_MAX_BYTES,
    )
    .map_err(|err| format!("读取 git remote 失败：{err}"))?;
    if truncated {
        return Err("git remote -v 输出被截断".to_string());
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

// ---------------------------------------------------------------------------
// 状态分类 / 分支匹配 / 时间展示
// ---------------------------------------------------------------------------

/// PR 展示状态（open / draft / merged / closed）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrDisplayState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PrDisplayState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Draft => "Draft",
            Self::Merged => "Merged",
            Self::Closed => "Closed",
        }
    }

    /// 状态图标（无图标字体依赖的 Unicode 字形）。
    pub fn icon(self) -> &'static str {
        match self {
            Self::Open => "●",
            Self::Draft => "◌",
            Self::Merged => "◆",
            Self::Closed => "✕",
        }
    }

    /// 状态色（RGB u32；UI 转 gpui Hsla）。
    pub fn color_u32(self) -> u32 {
        match self {
            Self::Open => 0x2fbf71,
            Self::Draft => 0x8b949e,
            Self::Merged => 0x8957e5,
            Self::Closed => 0xcf222e,
        }
    }
}

/// 从 PR 模型判定展示状态。
pub fn pr_display_state(pr: &PullRequest) -> PrDisplayState {
    if pr.is_merged() {
        PrDisplayState::Merged
    } else if pr.state.eq_ignore_ascii_case("open") {
        if pr.draft {
            PrDisplayState::Draft
        } else {
            PrDisplayState::Open
        }
    } else {
        PrDisplayState::Closed
    }
}

/// checks 状态色（UI 用；与 PR 状态色同一调色板）。
pub fn check_state_color_u32(state: CheckState) -> u32 {
    if state == CheckState::Success {
        0x2fbf71
    } else if state == CheckState::Failure || state.is_failure() {
        0xcf222e
    } else if state.is_pending() {
        0xe5b445
    } else {
        0x8b949e
    }
}

/// 是否为 fork PR（head repo 与 base repo 不同）。
pub fn is_fork_pr(pr: &PullRequest) -> bool {
    let head = pr
        .head
        .as_ref()
        .and_then(|head| head.repo.as_ref())
        .filter(|repo| !repo.full_name.is_empty());
    let base = pr
        .base
        .as_ref()
        .and_then(|base| base.repo.as_ref())
        .filter(|repo| !repo.full_name.is_empty());
    match (head, base) {
        (Some(head), Some(base)) => !head.full_name.eq_ignore_ascii_case(&base.full_name),
        _ => false,
    }
}

fn branch_ref_repo_name(branch: &BranchRef) -> Option<&str> {
    branch
        .repo
        .as_ref()
        .map(|repo| repo.full_name.as_str())
        .filter(|name| !name.is_empty())
}

/// PR 是否关联到当前本地分支：`head.ref == branch` 且 head repo 属于当前
/// 本地仓库的 GitHub remote 集合（fork PR 用 fork remote 的 full_name 匹配；
/// base 仓库本地分支不会误匹配 fork PR 的同名分支）。head repo 已删除时
/// 回退用 `head.label` 的 owner 匹配本地 remote owner。
pub fn match_pr_to_branch(pr: &PullRequest, branch: &str, local_full_names: &[String]) -> bool {
    let Some(head) = pr.head.as_ref() else {
        return false;
    };
    if head.ref_name != branch {
        return false;
    }
    if let Some(repo_name) = branch_ref_repo_name(head) {
        return local_full_names
            .iter()
            .any(|local| local.eq_ignore_ascii_case(repo_name));
    }
    if let Some(label) = head.label.as_deref()
        && let Some((owner, _)) = label.split_once(':')
    {
        return local_full_names.iter().any(|local| {
            local
                .split('/')
                .next()
                .is_some_and(|local_owner| local_owner.eq_ignore_ascii_case(owner))
        });
    }
    false
}

/// 分支关联 PR 排序：open/draft 优先，其次 merged、closed；同组按更新时间倒序。
pub fn sort_branch_prs(prs: &mut [PullRequest]) {
    prs.sort_by(|a, b| {
        let rank = |pr: &PullRequest| match pr_display_state(pr) {
            PrDisplayState::Open | PrDisplayState::Draft => 0u8,
            PrDisplayState::Merged => 1,
            PrDisplayState::Closed => 2,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| b.number.cmp(&a.number))
    });
}

/// ISO8601（`2027-01-02T04:05:06Z`）→ `2027-01-02 04:05`（未知返回 `—`）。
pub fn format_updated_at(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return "—".to_string();
    };
    if raw.len() >= 16 && raw.as_bytes()[10] == b'T' {
        format!("{} {}", &raw[..10], &raw[11..16])
    } else {
        raw.to_string()
    }
}

/// head 分支完整显示：`owner/repo:branch`（fork PR 明确展示 head repo）。
pub fn pr_head_label(pr: &PullRequest) -> String {
    let Some(head) = pr.head.as_ref() else {
        return "—".to_string();
    };
    match branch_ref_repo_name(head) {
        Some(repo) => format!("{repo}:{}", head.ref_name),
        None => head.ref_name.clone(),
    }
}

/// base 分支完整显示：`owner/repo:branch`。
pub fn pr_base_label(pr: &PullRequest) -> String {
    let Some(base) = pr.base.as_ref() else {
        return "—".to_string();
    };
    match branch_ref_repo_name(base) {
        Some(repo) => format!("{repo}:{}", base.ref_name),
        None => base.ref_name.clone(),
    }
}

// ---------------------------------------------------------------------------
// PR diff 合成（GitHub files patch → unified diff）
// ---------------------------------------------------------------------------

/// 合成 unified diff 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrPatchBuild {
    pub text: String,
    pub included_files: usize,
    pub skipped_files: usize,
    /// true = 达到字节上限，后续文件 patch 被跳过（降级）。
    pub truncated: bool,
}

fn push_file_header(out: &mut String, file: &PullRequestFile) {
    let name = file.filename.as_str();
    let old = file
        .previous_filename
        .as_deref()
        .filter(|old| !old.is_empty() && *old != name);
    let status = file.status.to_ascii_lowercase();
    let old_path = old.unwrap_or(name);
    out.push_str(&format!("diff --git a/{old_path} b/{name}\n"));
    match status.as_str() {
        "added" => {
            out.push_str("new file mode 100644\n--- /dev/null\n");
            out.push_str(&format!("+++ b/{name}\n"));
        }
        "removed" | "deleted" => {
            out.push_str("deleted file mode 100644\n");
            out.push_str(&format!("--- a/{name}\n"));
            out.push_str("+++ /dev/null\n");
        }
        "renamed" | "copied" if old.is_some() => {
            out.push_str(&format!("rename from {old_path}\nrename to {name}\n"));
            out.push_str(&format!("--- a/{old_path}\n"));
            out.push_str(&format!("+++ b/{name}\n"));
        }
        _ => {
            out.push_str(&format!("--- a/{name}\n"));
            out.push_str(&format!("+++ b/{name}\n"));
        }
    }
}

/// 把 GitHub PR files API 返回的 `patch` 片段合成为 unified diff 文本，
/// 总量超过 `max_bytes` 时停止纳入后续文件（降级）。
pub fn build_pr_patch(files: &[PullRequestFile], max_bytes: usize) -> PrPatchBuild {
    let mut text = String::new();
    let mut included = 0usize;
    let mut truncated = false;
    for file in files {
        let Some(patch) = file.patch.as_deref().filter(|p| !p.trim().is_empty()) else {
            continue;
        };
        let mut section = String::new();
        push_file_header(&mut section, file);
        section.push_str(patch);
        if !section.ends_with('\n') {
            section.push('\n');
        }
        if text.len() + section.len() > max_bytes {
            truncated = true;
            break;
        }
        text.push_str(&section);
        included += 1;
    }
    PrPatchBuild {
        text,
        included_files: included,
        skipped_files: files.len().saturating_sub(included),
        truncated,
    }
}

/// PR diff 数据（后台线程构建；含原始文件列表 + 解析后的 unified patch）。
#[derive(Clone)]
pub struct PrDiffData {
    pub files: Arc<Vec<PullRequestFile>>,
    pub parsed: Option<Arc<ParsedPatch>>,
    pub patch_bytes: usize,
    pub included_files: usize,
    pub skipped_files: usize,
    pub patch_truncated: bool,
    pub files_truncated: bool,
    pub parse_error: Option<String>,
    pub notice: Option<String>,
}

impl fmt::Debug for PrDiffData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrDiffData")
            .field("files", &self.files.len())
            .field("patch_bytes", &self.patch_bytes)
            .field("included_files", &self.included_files)
            .field("skipped_files", &self.skipped_files)
            .field("patch_truncated", &self.patch_truncated)
            .field("files_truncated", &self.files_truncated)
            .field("parse_error", &self.parse_error)
            .field("notice", &self.notice)
            .finish()
    }
}

fn build_pr_diff_data(files_result: PullRequestFiles, max_patch_bytes: usize) -> PrDiffData {
    let total_files = files_result.files.len();
    let build = build_pr_patch(&files_result.files, max_patch_bytes);
    let mut parsed = None;
    let mut parse_error = None;
    if !build.text.is_empty() {
        match ParsedPatch::parse(&build.text) {
            Ok(parsed_patch) => parsed = Some(Arc::new(parsed_patch)),
            Err(err) => parse_error = Some(err),
        }
    }
    let notice = if let Some(err) = &parse_error {
        Some(format!("PR patch 解析失败：{err}"))
    } else if total_files == 0 {
        Some("该 PR 没有文件变更".to_string())
    } else if build.truncated {
        Some(format!(
            "PR patch 总量超过 {} KiB 上限 → 已降级：仅显示前 {} / {} 个文件的 patch（其余文件仅列在文件列表）",
            max_patch_bytes / 1024,
            build.included_files,
            total_files
        ))
    } else if parsed.is_none() {
        Some("GitHub 未返回可显示的文本 patch（二进制文件或 patch 过大）".to_string())
    } else if files_result.truncated {
        Some(format!(
            "PR 文件数超过分页上限，已加载前 {total_files} 个文件（文件列表可能不完整）"
        ))
    } else if build.skipped_files > 0 {
        Some(format!(
            "{} 个文件没有文本 patch（二进制或 GitHub 未返回），已在文件列表标注",
            build.skipped_files
        ))
    } else {
        None
    };
    PrDiffData {
        files: Arc::new(files_result.files),
        parsed,
        patch_bytes: build.text.len(),
        included_files: build.included_files,
        skipped_files: build.skipped_files,
        patch_truncated: build.truncated,
        files_truncated: files_result.truncated,
        parse_error,
        notice,
    }
}

// ---------------------------------------------------------------------------
// API 抽象（生产：GitHubPrApi；测试：fake client）
// ---------------------------------------------------------------------------

/// PR 面板数据访问抽象。
///
/// 读方法为 #66 只读面板实现；写方法（#67）必须由 UI 显式确认后调用，
/// 默认实现返回「不支持写操作」（旧 fake 实现无需改动；调用日志仍只有
/// 读操作路径）。
pub trait PrApi: Send + Sync {
    fn list_pull_requests(&self, filter: PrFilter) -> Result<Vec<PullRequest>, GitHubError>;
    fn pull_requests_for_branch(&self, branch: &str) -> Result<Vec<PullRequest>, GitHubError>;
    fn pull_request_detail(&self, number: u64) -> Result<PullRequestDetail, GitHubError>;
    fn pull_request_checks(&self, head_sha: &str) -> Result<CheckStatus, GitHubError>;
    fn pull_request_files(&self, number: u64) -> Result<PullRequestFiles, GitHubError>;

    // ----- 写操作（#67；全部需要用户显式确认，不自动执行） ----------------

    fn create_pull_request(
        &self,
        _request: CreatePullRequest,
    ) -> Result<PullRequestDetail, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持创建 PR".into()))
    }

    fn create_comment(&self, _number: u64, _body: &str) -> Result<IssueComment, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持评论".into()))
    }

    fn create_review(
        &self,
        _number: u64,
        _request: CreateReviewRequest,
    ) -> Result<ReviewResponse, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持审核".into()))
    }

    fn create_review_comment(
        &self,
        _number: u64,
        _request: InlineCommentRequest,
    ) -> Result<ReviewComment, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持行内评论".into()))
    }

    fn update_metadata(
        &self,
        _number: u64,
        _request: UpdatePullRequestMetadata,
    ) -> Result<PullRequestDetail, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持更新元数据".into()))
    }

    fn merge_pull_request(
        &self,
        _number: u64,
        _request: MergePullRequest,
    ) -> Result<MergeResult, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持合并".into()))
    }

    fn delete_branch(&self, _branch: &str) -> Result<(), GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持删除分支".into()))
    }

    fn close_pull_request(&self, _number: u64) -> Result<PullRequestDetail, GitHubError> {
        Err(GitHubError::Config("当前 PR API 不支持关闭 PR".into()))
    }

    /// 关注仓库 open PR 的通知轮询快照（#68；默认返回空，不产生通知）。
    fn watched_pr_states(&self) -> Result<Vec<PrWatchState>, GitHubError> {
        Ok(Vec::new())
    }

    /// 执行 checks rerun 请求（#68；必须由 UI 显式确认后调用）。
    fn rerun_requests(&self, _requests: &[RerunRequest]) -> Result<usize, GitHubError> {
        Err(GitHubError::Config(
            "当前 PR API 不支持 rerun checks".into(),
        ))
    }
}

/// 生产实现：包装 `github::GitHubClient`（REST + GraphQL）。
pub struct GitHubPrApi {
    client: GitHubClient,
    owner: String,
    repo: String,
    files_max_pages: usize,
}

impl fmt::Debug for GitHubPrApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubPrApi")
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .field("host", &self.client.host().name)
            .finish()
    }
}

impl GitHubPrApi {
    pub fn new(
        client: GitHubClient,
        owner: impl Into<String>,
        repo: impl Into<String>,
        files_max_pages: usize,
    ) -> Self {
        Self {
            client,
            owner: owner.into(),
            repo: repo.into(),
            files_max_pages: files_max_pages.max(1),
        }
    }
}

impl PrApi for GitHubPrApi {
    fn list_pull_requests(&self, filter: PrFilter) -> Result<Vec<PullRequest>, GitHubError> {
        self.client
            .list_pull_requests_graphql(&self.owner, &self.repo, filter)
    }

    fn pull_requests_for_branch(&self, branch: &str) -> Result<Vec<PullRequest>, GitHubError> {
        self.client
            .find_pull_requests_for_branch(&self.owner, &self.repo, branch)
    }

    fn pull_request_detail(&self, number: u64) -> Result<PullRequestDetail, GitHubError> {
        self.client
            .get_pull_request(&self.owner, &self.repo, number)
    }

    fn pull_request_checks(&self, head_sha: &str) -> Result<CheckStatus, GitHubError> {
        self.client.get_pr_checks(&self.owner, &self.repo, head_sha)
    }

    fn pull_request_files(&self, number: u64) -> Result<PullRequestFiles, GitHubError> {
        self.client
            .get_pull_request_files(&self.owner, &self.repo, number, self.files_max_pages)
    }

    fn create_pull_request(
        &self,
        request: CreatePullRequest,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.client
            .create_pull_request(&self.owner, &self.repo, &request)
    }

    fn create_comment(&self, number: u64, body: &str) -> Result<IssueComment, GitHubError> {
        self.client
            .create_issue_comment(&self.owner, &self.repo, number, body)
    }

    fn create_review(
        &self,
        number: u64,
        request: CreateReviewRequest,
    ) -> Result<ReviewResponse, GitHubError> {
        self.client
            .create_review(&self.owner, &self.repo, number, &request)
    }

    fn create_review_comment(
        &self,
        number: u64,
        request: InlineCommentRequest,
    ) -> Result<ReviewComment, GitHubError> {
        self.client
            .create_review_comment(&self.owner, &self.repo, number, &request)
    }

    fn update_metadata(
        &self,
        number: u64,
        request: UpdatePullRequestMetadata,
    ) -> Result<PullRequestDetail, GitHubError> {
        self.client
            .update_pull_request_metadata(&self.owner, &self.repo, number, &request)
    }

    fn merge_pull_request(
        &self,
        number: u64,
        request: MergePullRequest,
    ) -> Result<MergeResult, GitHubError> {
        self.client
            .merge_pull_request(&self.owner, &self.repo, number, &request)
    }

    fn delete_branch(&self, branch: &str) -> Result<(), GitHubError> {
        self.client.delete_branch(&self.owner, &self.repo, branch)
    }

    fn close_pull_request(&self, number: u64) -> Result<PullRequestDetail, GitHubError> {
        self.client
            .close_pull_request(&self.owner, &self.repo, number)
    }

    fn watched_pr_states(&self) -> Result<Vec<PrWatchState>, GitHubError> {
        self.client
            .get_watched_pull_requests(&self.owner, &self.repo)
    }

    fn rerun_requests(&self, requests: &[RerunRequest]) -> Result<usize, GitHubError> {
        let mut sent = 0usize;
        for request in requests {
            match request {
                RerunRequest::WorkflowRerun {
                    run_id,
                    failed_only,
                } => {
                    let mode = if *failed_only {
                        RerunMode::FailedOnly
                    } else {
                        RerunMode::All
                    };
                    self.client
                        .rerun_workflow_run(&self.owner, &self.repo, *run_id, mode)?;
                }
                RerunRequest::CheckRunRerequest { check_run_id } => {
                    self.client
                        .rerequest_check_run(&self.owner, &self.repo, *check_run_id)?;
                }
            }
            sent += 1;
        }
        Ok(sent)
    }
}

/// 测试注入：从 host + token 构造 fake/自定义 API（生产走默认 `GitHubPrApi`）。
pub type PrApiFactory =
    Arc<dyn Fn(GitHubHost, SecretToken) -> Result<Arc<dyn PrApi>, GitHubError> + Send + Sync>;

/// 测试注入：WorkbenchView 为每个仓库标签创建 PR Hub 的覆盖工厂
/// （未设置时走生产 `PrConfig::production` + keychain）。
pub type PrHubFactory = Arc<dyn Fn(&Path, Arc<dyn GitEngine>) -> Arc<PrHub> + Send + Sync>;

/// 全局 PR Hub 工厂覆盖（测试用；避免 WorkbenchView 触碰真实 keychain）。
#[derive(Default)]
pub struct PrHubFactoryOverride {
    pub factory: Option<PrHubFactory>,
}

impl gpui_kit::Global for PrHubFactoryOverride {}

/// PR Hub 选项（刷新间隔 / diff 降级上限；测试可调小以覆盖降级路径）。
#[derive(Debug, Clone)]
pub struct PrOptions {
    pub auto_refresh: Duration,
    /// 通知轮询最小间隔（#68；默认 20s，限频不刷屏）。
    pub notification_poll: Duration,
    pub max_patch_bytes: usize,
    pub files_max_pages: usize,
}

impl Default for PrOptions {
    fn default() -> Self {
        Self {
            auto_refresh: PR_AUTO_REFRESH_INTERVAL,
            notification_poll: NOTIFICATION_POLL_INTERVAL,
            max_patch_bytes: PR_DIFF_MAX_PATCH_BYTES,
            files_max_pages: PR_FILES_MAX_PAGES,
        }
    }
}

/// 生产配置（仓库 + 账号元数据 + token store；token 本身只在后台读取后
/// 交给 `GitHubClient`，不进入 PrHub 字段 / 日志）。
#[derive(Clone)]
pub struct PrConfig {
    pub repo_path: PathBuf,
    pub engine: Arc<dyn GitEngine>,
    pub token_store: Arc<dyn TokenStore>,
    pub configured_host: String,
    pub login: String,
    pub options: PrOptions,
    pub api_factory: Option<PrApiFactory>,
}

impl PrConfig {
    pub fn production(
        engine: Arc<dyn GitEngine>,
        repo_path: PathBuf,
        token_store: Arc<dyn TokenStore>,
        configured_host: String,
        login: String,
    ) -> Self {
        Self {
            repo_path,
            engine,
            token_store,
            configured_host,
            login,
            options: PrOptions::default(),
            api_factory: None,
        }
    }
}

// ---------------------------------------------------------------------------
// PrHub：后台加载 + 快照
// ---------------------------------------------------------------------------

/// 仓库 / 账号解析阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrPhase {
    Initializing,
    Ready {
        host: String,
        full_name: String,
        remote_name: String,
    },
    NoGithubRemote {
        detail: String,
    },
    NotConnected {
        host: String,
    },
    Error(String),
}

impl PrPhase {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// PR 写操作 / 本地操作类别（用于结果报告与 UI 展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrActionKind {
    Checkout,
    OpenWorktree,
    CreatePullRequest,
    Comment,
    Review,
    InlineComment,
    UpdateMetadata,
    Merge,
    ClosePullRequest,
    RerunChecks,
    DeleteLocalBranch,
}

impl PrActionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Checkout => "Checkout PR",
            Self::OpenWorktree => "在 worktree 中打开 PR",
            Self::CreatePullRequest => "创建 PR",
            Self::Comment => "评论",
            Self::Review => "审核",
            Self::InlineComment => "行内评论",
            Self::UpdateMetadata => "更新元数据",
            Self::Merge => "合并 PR",
            Self::ClosePullRequest => "关闭 PR",
            Self::RerunChecks => "Rerun checks",
            Self::DeleteLocalBranch => "删除本地分支",
        }
    }
}

/// 最近一次写操作 / 本地操作的结果（成功或分类错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrActionReport {
    pub action: PrActionKind,
    pub success: bool,
    pub message: String,
    pub error_kind: Option<PrErrorKind>,
    pub pr_number: Option<u64>,
}

/// PR Hub 一致性快照（UI 泵轮询；只在 revision 变化时应用）。
#[derive(Clone)]
pub struct PrSnapshot {
    pub revision: u64,
    pub initializing: bool,
    pub phase: PrPhase,
    pub login: String,
    pub current_branch: Option<String>,
    pub branch_prs: Arc<HashMap<String, Vec<PullRequest>>>,
    pub branch_loading: bool,
    pub branch_error: Option<String>,
    pub list_filter: PrFilter,
    pub list: Arc<Vec<PullRequest>>,
    pub list_loading: bool,
    pub list_error: Option<String>,
    pub list_updated_at: Option<Instant>,
    pub selected: Option<u64>,
    pub detail: Option<Arc<PullRequestDetail>>,
    pub detail_loading: bool,
    pub detail_error: Option<String>,
    pub checks: Option<Arc<CheckStatus>>,
    pub checks_loading: bool,
    pub checks_error: Option<String>,
    pub diff: Option<Arc<PrDiffData>>,
    pub diff_loading: bool,
    pub diff_error: Option<String>,
    pub rate_limited_until: Option<Instant>,
    /// 写操作 / checkout 正在后台执行。
    pub write_busy: bool,
    /// 最近一次写操作结果（成功或分类错误）。
    pub action_result: Option<Arc<PrActionReport>>,
    /// 最近一次成功的 checkout / worktree 结果。
    pub checkout_result: Option<Arc<PrCheckoutOutcome>>,
    /// 高信号通知事件（最新在前；#68）。
    pub notifications: Arc<Vec<NotificationEvent>>,
    pub notifications_loading: bool,
    pub notifications_error: Option<String>,
    pub notifications_updated_at: Option<Instant>,
    /// 分支清理视图（#68；None = 尚未加载）。
    pub cleanup: Option<Arc<Vec<BranchCleanupItem>>>,
    pub cleanup_loading: bool,
    pub cleanup_error: Option<String>,
    pub cleanup_selected: Option<String>,
}

impl PrSnapshot {
    /// 是否仍有后台请求在飞（泵按高频轮询）。
    pub fn is_busy(&self) -> bool {
        self.initializing
            || self.branch_loading
            || self.list_loading
            || self.detail_loading
            || self.checks_loading
            || self.diff_loading
            || self.notifications_loading
            || self.cleanup_loading
            || self.write_busy
    }

    /// 未读通知数量（徽标用）。
    pub fn unread_notifications(&self) -> usize {
        self.notifications
            .iter()
            .filter(|event| !event.read)
            .count()
    }

    /// 当前选中的清理分支项。
    pub fn selected_cleanup_item(&self) -> Option<&BranchCleanupItem> {
        let selected = self.cleanup_selected.as_deref()?;
        self.cleanup
            .as_ref()?
            .iter()
            .find(|item| item.branch == selected)
    }

    /// 当前分支关联的 PR（按 open/draft > merged > closed、更新时间倒序）。
    pub fn branch_prs_for(&self, branch: &str) -> &[PullRequest] {
        self.branch_prs
            .get(branch)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// 当前分支的主 PR（徽标默认跳转目标）。
    pub fn primary_pr_for_branch(&self, branch: &str) -> Option<&PullRequest> {
        self.branch_prs_for(branch).first()
    }

    /// 当前 HEAD 分支的主 PR。
    pub fn current_branch_primary_pr(&self) -> Option<&PullRequest> {
        self.current_branch
            .as_deref()
            .and_then(|branch| self.primary_pr_for_branch(branch))
    }
}

struct PrInner {
    revision: u64,
    phase: PrPhase,
    initializing: bool,
    init_generation: u64,
    configured_host: String,
    login: String,
    api: Option<Arc<dyn PrApi>>,
    target: Option<GitHubRemote>,
    local_full_names: Vec<String>,
    current_branch: Option<String>,
    branch_prs: Arc<HashMap<String, Vec<PullRequest>>>,
    branch_loading: bool,
    branch_error: Option<String>,
    branch_generation: u64,
    list_filter: PrFilter,
    list: Arc<Vec<PullRequest>>,
    list_loading: bool,
    list_error: Option<String>,
    list_updated_at: Option<Instant>,
    list_generation: u64,
    selected: Option<u64>,
    detail: Option<Arc<PullRequestDetail>>,
    detail_loading: bool,
    detail_error: Option<String>,
    detail_generation: u64,
    checks: Option<Arc<CheckStatus>>,
    checks_loading: bool,
    checks_error: Option<String>,
    diff: Option<Arc<PrDiffData>>,
    diff_loading: bool,
    diff_error: Option<String>,
    diff_generation: u64,
    rate_limited_until: Option<Instant>,
    last_auto_refresh: Option<Instant>,
    write_busy: bool,
    write_generation: u64,
    action_result: Option<Arc<PrActionReport>>,
    checkout_result: Option<Arc<PrCheckoutOutcome>>,
    detector: NotificationDetector,
    notifications: Vec<NotificationEvent>,
    notifications_loading: bool,
    notifications_error: Option<String>,
    notifications_updated_at: Option<Instant>,
    notifications_generation: u64,
    last_notifications_poll: Option<Instant>,
    cleanup: Option<Arc<Vec<BranchCleanupItem>>>,
    cleanup_loading: bool,
    cleanup_error: Option<String>,
    cleanup_selected: Option<String>,
    cleanup_generation: u64,
    options: PrOptions,
}

impl PrInner {
    fn new(phase: PrPhase, options: PrOptions, configured_host: String, login: String) -> Self {
        Self {
            revision: 0,
            phase,
            initializing: false,
            init_generation: 0,
            configured_host,
            login,
            api: None,
            target: None,
            local_full_names: Vec::new(),
            current_branch: None,
            branch_prs: Arc::new(HashMap::new()),
            branch_loading: false,
            branch_error: None,
            branch_generation: 0,
            list_filter: PrFilter::Open,
            list: Arc::new(Vec::new()),
            list_loading: false,
            list_error: None,
            list_updated_at: None,
            list_generation: 0,
            selected: None,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_generation: 0,
            checks: None,
            checks_loading: false,
            checks_error: None,
            diff: None,
            diff_loading: false,
            diff_error: None,
            diff_generation: 0,
            rate_limited_until: None,
            last_auto_refresh: None,
            write_busy: false,
            write_generation: 0,
            action_result: None,
            checkout_result: None,
            detector: NotificationDetector::new(),
            notifications: Vec::new(),
            notifications_loading: false,
            notifications_error: None,
            notifications_updated_at: None,
            notifications_generation: 0,
            last_notifications_poll: None,
            cleanup: None,
            cleanup_loading: false,
            cleanup_error: None,
            cleanup_selected: None,
            cleanup_generation: 0,
            options,
        }
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    fn note_error(&mut self, err: &GitHubError) {
        if let GitHubError::RateLimited { reset_at } = err {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let wait = reset_at
                .map(|reset| reset.saturating_sub(now))
                .unwrap_or(PR_AUTO_REFRESH_INTERVAL.as_secs())
                .max(1);
            self.rate_limited_until = Some(Instant::now() + Duration::from_secs(wait));
        }
    }

    fn snapshot(&self) -> PrSnapshot {
        PrSnapshot {
            revision: self.revision,
            initializing: self.initializing,
            phase: self.phase.clone(),
            login: self.login.clone(),
            current_branch: self.current_branch.clone(),
            branch_prs: Arc::clone(&self.branch_prs),
            branch_loading: self.branch_loading,
            branch_error: self.branch_error.clone(),
            list_filter: self.list_filter,
            list: Arc::clone(&self.list),
            list_loading: self.list_loading,
            list_error: self.list_error.clone(),
            list_updated_at: self.list_updated_at,
            selected: self.selected,
            detail: self.detail.clone(),
            detail_loading: self.detail_loading,
            detail_error: self.detail_error.clone(),
            checks: self.checks.clone(),
            checks_loading: self.checks_loading,
            checks_error: self.checks_error.clone(),
            diff: self.diff.clone(),
            diff_loading: self.diff_loading,
            diff_error: self.diff_error.clone(),
            rate_limited_until: self.rate_limited_until,
            write_busy: self.write_busy,
            action_result: self.action_result.clone(),
            checkout_result: self.checkout_result.clone(),
            notifications: Arc::new(self.notifications.clone()),
            notifications_loading: self.notifications_loading,
            notifications_error: self.notifications_error.clone(),
            notifications_updated_at: self.notifications_updated_at,
            cleanup: self.cleanup.clone(),
            cleanup_loading: self.cleanup_loading,
            cleanup_error: self.cleanup_error.clone(),
            cleanup_selected: self.cleanup_selected.clone(),
        }
    }
}

/// 每仓库标签一个 GitHub PR Hub（后台加载 + 快照；只读）。
pub struct PrHub {
    repo_path: PathBuf,
    engine: Arc<dyn GitEngine>,
    token_store: Arc<dyn TokenStore>,
    api_factory: Option<PrApiFactory>,
    inner: Mutex<PrInner>,
}

impl fmt::Debug for PrHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrHub")
            .field("repo_path", &self.repo_path)
            .field("revision", &self.snapshot().revision)
            .finish()
    }
}

fn format_api_error(err: &GitHubError) -> String {
    match err {
        GitHubError::AuthExpired => {
            "GitHub 认证已过期或 token 无效：请到 Preferences → Accounts 重新连接".to_string()
        }
        GitHubError::RateLimited { .. } => format!("{err}（已退避，稍后自动重试或手动刷新）"),
        other => other.to_string(),
    }
}

impl PrHub {
    /// 生产路径：检测 remote / 读取 keychain token / 构造客户端并开始加载。
    pub fn new_production(config: PrConfig) -> Arc<Self> {
        let mut inner = PrInner::new(
            PrPhase::Initializing,
            config.options.clone(),
            config.configured_host,
            config.login,
        );
        inner.bump();
        let hub = Arc::new(Self {
            repo_path: config.repo_path,
            engine: config.engine,
            token_store: config.token_store,
            api_factory: config.api_factory,
            inner: Mutex::new(inner),
        });
        hub.spawn_init();
        hub
    }

    /// 测试/注入路径：直接给定 API、目标仓库与本地仓库身份集合。
    pub fn new_with_api(
        engine: Arc<dyn GitEngine>,
        repo_path: PathBuf,
        api: Arc<dyn PrApi>,
        target: GitHubRemote,
        local_full_names: Vec<String>,
        remote_name: impl Into<String>,
        options: PrOptions,
    ) -> Arc<Self> {
        let remote_name = remote_name.into();
        let phase = PrPhase::Ready {
            host: target.host.name.clone(),
            full_name: target.full_name(),
            remote_name: remote_name.clone(),
        };
        let mut inner = PrInner::new(phase, options, target.host.name.clone(), String::new());
        inner.api = Some(api);
        inner.target = Some(target);
        inner.local_full_names = local_full_names;
        inner.bump();
        let hub = Arc::new(Self {
            repo_path,
            engine,
            token_store: Arc::new(github::MemoryTokenStore::new()),
            api_factory: None,
            inner: Mutex::new(inner),
        });
        hub.refresh_all();
        hub
    }

    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    pub fn snapshot(&self) -> PrSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// 更新账号元数据（Preferences 里重新连接后，刷新会重新读取 token）。
    pub fn update_account(&self, configured_host: String, login: String) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.configured_host = configured_host;
        inner.login = login;
    }

    /// 切换列表状态过滤（立即后台加载；generation 令牌丢弃旧结果）。
    pub fn set_filter(self: &Arc<Self>, filter: PrFilter) {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.list_filter = filter;
            inner.bump();
        }
        if self.api_and_target().is_some() {
            self.start_list_refresh();
        } else {
            self.refresh_all();
        }
    }

    /// 手动刷新 / 重试入口：ready 时刷新列表 + 分支关联 + 已选 PR；否则重试
    /// remote / keychain 初始化（Preferences 连接账号后点刷新即可恢复）。
    pub fn refresh_all(self: &Arc<Self>) {
        let (ready, initializing) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !inner.initializing {
                inner.last_auto_refresh = Some(Instant::now());
            }
            (
                inner.api.is_some() && inner.target.is_some(),
                inner.initializing,
            )
        };
        if ready {
            self.start_list_refresh();
            self.start_branch_refresh();
            let selected = self.snapshot().selected;
            if let Some(number) = selected {
                self.reload_selected(number);
            }
        } else if !initializing {
            self.spawn_init();
        }
    }

    fn reload_selected(self: &Arc<Self>, number: u64) {
        self.begin_selection(number);
        self.spawn_detail_and_checks(number);
        self.spawn_diff(number);
    }

    /// 选中一个 PR：清空旧详情/checks/diff 并后台加载（只读）。
    pub fn select_pr(self: &Arc<Self>, number: u64) {
        if self.api_and_target().is_none() {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.selected = Some(number);
            inner.bump();
            return;
        }
        self.reload_selected(number);
    }

    // ----- 写操作 / checkout（#67；全部由 UI 显式确认后调用） ----------------

    fn report_without_api(&self, action: PrActionKind, number: Option<u64>, message: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.action_result = Some(Arc::new(PrActionReport {
            action,
            success: false,
            message: message.to_string(),
            error_kind: None,
            pr_number: number,
        }));
        inner.bump();
        false
    }

    fn begin_write(&self) -> Option<u64> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.write_busy {
            return None;
        }
        inner.write_busy = true;
        inner.write_generation += 1;
        inner.action_result = None;
        inner.bump();
        Some(inner.write_generation)
    }

    fn finish_write(
        self: &Arc<Self>,
        generation: u64,
        report: PrActionReport,
        error: Option<&GitHubError>,
        refresh: bool,
    ) {
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.write_generation != generation {
                return;
            }
            inner.write_busy = false;
            if let Some(err) = error {
                inner.note_error(err);
            }
            inner.action_result = Some(Arc::new(report));
            inner.bump();
        }
        if refresh {
            self.refresh_all();
        }
    }

    fn spawn_api_write<F>(
        self: &Arc<Self>,
        action: PrActionKind,
        number: Option<u64>,
        run: F,
    ) -> bool
    where
        F: FnOnce(Arc<dyn PrApi>) -> Result<String, GitHubError> + Send + 'static,
    {
        let Some((api, _target)) = self.api_and_target() else {
            return self.report_without_api(
                action,
                number,
                "PR API 未就绪（无 GitHub remote 或未连接账号）",
            );
        };
        let Some(generation) = self.begin_write() else {
            return false;
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-write".into())
            .spawn(move || {
                let (report, error, refresh) = match run(api) {
                    Ok(message) => (
                        PrActionReport {
                            action,
                            success: true,
                            message,
                            error_kind: None,
                            pr_number: number,
                        },
                        None,
                        true,
                    ),
                    Err(err) => (
                        PrActionReport {
                            action,
                            success: false,
                            message: describe_pr_error(&err),
                            error_kind: Some(classify_pr_error(&err)),
                            pr_number: number,
                        },
                        Some(err),
                        false,
                    ),
                };
                hub.finish_write(generation, report, error.as_ref(), refresh);
            });
        if let Err(err) = spawned {
            let report = PrActionReport {
                action,
                success: false,
                message: format!("无法启动后台写线程：{err}"),
                error_kind: None,
                pr_number: number,
            };
            self.finish_write(generation, report, None, false);
            false
        } else {
            true
        }
    }

    /// 创建 PR（须由用户确认 UI 显式触发）；成功后选中新 PR 并刷新。
    pub fn create_pull_request(self: &Arc<Self>, request: CreatePullRequest) -> bool {
        let Some((api, _target)) = self.api_and_target() else {
            return self.report_without_api(
                PrActionKind::CreatePullRequest,
                None,
                "PR API 未就绪（无 GitHub remote 或未连接账号）",
            );
        };
        let Some(generation) = self.begin_write() else {
            return false;
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-create".into())
            .spawn(move || match api.create_pull_request(request) {
                Ok(detail) => {
                    let number = detail.pull.number;
                    let report = PrActionReport {
                        action: PrActionKind::CreatePullRequest,
                        success: true,
                        message: format!("已创建 PR #{}：{}", number, detail.pull.html_url),
                        error_kind: None,
                        pr_number: Some(number),
                    };
                    hub.finish_write(generation, report, None, true);
                    hub.select_pr(number);
                }
                Err(err) => {
                    let report = PrActionReport {
                        action: PrActionKind::CreatePullRequest,
                        success: false,
                        message: describe_pr_error(&err),
                        error_kind: Some(classify_pr_error(&err)),
                        pr_number: None,
                    };
                    hub.finish_write(generation, report, Some(&err), false);
                }
            });
        if let Err(err) = spawned {
            let report = PrActionReport {
                action: PrActionKind::CreatePullRequest,
                success: false,
                message: format!("无法启动后台写线程：{err}"),
                error_kind: None,
                pr_number: None,
            };
            self.finish_write(generation, report, None, false);
            false
        } else {
            true
        }
    }

    /// 提交普通评论。
    pub fn submit_comment(self: &Arc<Self>, number: u64, body: String) -> bool {
        self.spawn_api_write(PrActionKind::Comment, Some(number), move |api| {
            let comment = api.create_comment(number, &body)?;
            Ok(format!(
                "已评论 PR #{number}{}",
                comment
                    .html_url
                    .as_deref()
                    .map(|url| format!("：{url}"))
                    .unwrap_or_default()
            ))
        })
    }

    /// 提交审核（approve / request changes / comment，可带行内评论）。
    pub fn submit_review(self: &Arc<Self>, number: u64, request: CreateReviewRequest) -> bool {
        self.spawn_api_write(PrActionKind::Review, Some(number), move |api| {
            let event = request.event.label();
            let inline_count = request.comments.len();
            let review = api.create_review(number, request)?;
            Ok(format!(
                "已提交 PR #{number} 审核：{event}（state={}，行内评论 {inline_count} 条）",
                review.state
            ))
        })
    }

    /// 提交行内评论（file + line + side；可含 suggestion 块）。
    pub fn submit_inline_comment(
        self: &Arc<Self>,
        number: u64,
        request: InlineCommentRequest,
    ) -> bool {
        self.spawn_api_write(PrActionKind::InlineComment, Some(number), move |api| {
            let path = request.path.clone();
            let line = request.line;
            api.create_review_comment(number, request)?;
            Ok(format!(
                "已提交 PR #{number} 行内评论：{}:{}",
                path,
                line.map(|line| line.to_string())
                    .unwrap_or_else(|| "?".to_string())
            ))
        })
    }

    /// 更新 PR 元数据（title/body/base/reviewers/assignees/milestone/labels）。
    pub fn update_pr_metadata(
        self: &Arc<Self>,
        number: u64,
        request: UpdatePullRequestMetadata,
    ) -> bool {
        self.spawn_api_write(PrActionKind::UpdateMetadata, Some(number), move |api| {
            if request.is_empty() {
                return Err(GitHubError::Config("没有需要更新的元数据字段".into()));
            }
            api.update_metadata(number, request)?;
            Ok(format!("已更新 PR #{number} 元数据并刷新状态"))
        })
    }

    /// 合并 PR（遵守分支保护与必需 checks；可选删除同仓 head 分支）。
    /// 合并成功后刷新 PR 状态；删除分支失败不会掩盖已合并事实。
    pub fn merge_pr(
        self: &Arc<Self>,
        number: u64,
        request: MergePullRequest,
        delete_branch: bool,
    ) -> bool {
        let (head_branch, head_deletable, is_fork) = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match inner.detail.as_ref() {
                Some(detail) if detail.pull.number == number => {
                    let pr = &detail.pull;
                    let fork = is_fork_pr(pr);
                    let head = pr
                        .head
                        .as_ref()
                        .map(|head| head.ref_name.clone())
                        .filter(|branch| !branch.is_empty());
                    let base = pr
                        .base
                        .as_ref()
                        .map(|base| base.ref_name.clone())
                        .unwrap_or_default();
                    let deletable = !fork && head.as_deref().is_some_and(|branch| branch != base);
                    (head, deletable, fork)
                }
                _ => (None, false, false),
            }
        };
        self.spawn_api_write(PrActionKind::Merge, Some(number), move |api| {
            let method = request.merge_method;
            let merged = api.merge_pull_request(number, request)?;
            let mut message = format!(
                "已合并 PR #{number}（{}，merge commit {}）",
                method.as_str(),
                merged.sha.as_deref().unwrap_or("—")
            );
            if delete_branch {
                if head_deletable && let Some(branch) = &head_branch {
                    match api.delete_branch(branch) {
                        Ok(()) => message.push_str(&format!("；已删除远程分支 {branch}")),
                        Err(err) => message.push_str(&format!(
                            "；但删除远程分支 {branch} 失败：{}",
                            describe_pr_error(&err)
                        )),
                    }
                } else if is_fork {
                    message.push_str("；fork PR 的分支位于 fork 仓库，未从 base 仓库删除");
                } else {
                    message.push_str("；未删除分支（head 分支不可删除或未知）");
                }
            }
            Ok(message)
        })
    }

    /// 关闭 PR（成功后刷新状态）。
    pub fn close_pr(self: &Arc<Self>, number: u64) -> bool {
        self.spawn_api_write(PrActionKind::ClosePullRequest, Some(number), move |api| {
            let closed = api.close_pull_request(number)?;
            Ok(format!(
                "已关闭 PR #{number}（state={}）",
                closed.pull.state
            ))
        })
    }

    // ----- Checks rerun（#68；必须由 UI 显式确认后调用） ---------------------

    /// 按模式从当前选中 PR 的 checks 快照规划并执行 rerun；成功后刷新
    /// 列表 / 详情 / checks / diff。
    pub fn rerun_checks(self: &Arc<Self>, mode: RerunMode) -> bool {
        let Some(_api) = self.api_and_target() else {
            let number = self.snapshot().selected;
            return self.report_without_api(
                PrActionKind::RerunChecks,
                number,
                "PR API 未就绪（无 GitHub remote 或未连接账号）",
            );
        };
        let (number, checks) = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (inner.selected, inner.checks.clone())
        };
        let Some(checks) = checks else {
            return self.report_without_api(
                PrActionKind::RerunChecks,
                number,
                "尚未加载该 PR 的 checks 数据，无法 rerun",
            );
        };
        let plan = plan_check_rerun(&checks, mode);
        if plan.is_empty() {
            return self.report_without_api(
                PrActionKind::RerunChecks,
                number,
                &format!("{}：没有可 rerun 的 checks", mode.label()),
            );
        }
        self.spawn_api_write(PrActionKind::RerunChecks, number, move |api| {
            let sent = api.rerun_requests(&plan.requests)?;
            let described = plan
                .requests
                .iter()
                .map(RerunRequest::describe)
                .collect::<Vec<_>>()
                .join("；");
            Ok(format!(
                "{}：已发送 {sent} 个 rerun 请求（{described}）",
                plan.mode.label()
            ))
        })
    }

    // ----- 高信号通知（#68；轮询限频、不刷屏） ------------------------------

    /// 当前仓库未读通知数量。
    pub fn unread_notifications(&self) -> usize {
        self.snapshot().unread_notifications()
    }

    /// 立即轮询通知（手动刷新；不受限频间隔限制）。
    pub fn poll_notifications(self: &Arc<Self>) -> bool {
        self.start_notifications_poll()
    }

    /// 自动轮询通知（限频：`options.notification_poll`；rate limit 退避中
    /// 或已有轮询在飞时跳过）。
    pub fn maybe_poll_notifications(self: &Arc<Self>) -> bool {
        let trigger = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let blocked = inner.options.notification_poll.is_zero()
                || inner.initializing
                || inner.api.is_none()
                || inner.target.is_none()
                || inner.notifications_loading
                || inner
                    .rate_limited_until
                    .is_some_and(|until| Instant::now() < until);
            if blocked {
                false
            } else {
                let due = inner
                    .last_notifications_poll
                    .is_none_or(|last| last.elapsed() >= inner.options.notification_poll);
                if due {
                    inner.last_notifications_poll = Some(Instant::now());
                }
                due
            }
        };
        if trigger {
            self.start_notifications_poll()
        } else {
            false
        }
    }

    fn start_notifications_poll(self: &Arc<Self>) -> bool {
        let Some((api, target)) = self.api_and_target() else {
            return false;
        };
        let generation = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.notifications_loading {
                return false;
            }
            inner.notifications_generation += 1;
            inner.notifications_loading = true;
            inner.notifications_error = None;
            inner.last_notifications_poll = Some(Instant::now());
            inner.bump();
            inner.notifications_generation
        };
        let hub = Arc::clone(self);
        let host = target.host.name.clone();
        let repo = target.full_name();
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-notify".into())
            .spawn(move || {
                let result = api.watched_pr_states();
                hub.finish_notifications(generation, &host, &repo, result);
            });
        if let Err(err) = spawned {
            self.finish_notifications(
                generation,
                &target.host.name,
                &target.full_name(),
                Err(GitHubError::Network(format!("无法启动通知轮询线程：{err}"))),
            );
            false
        } else {
            true
        }
    }

    fn finish_notifications(
        &self,
        generation: u64,
        host: &str,
        repo: &str,
        result: Result<Vec<PrWatchState>, GitHubError>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.notifications_generation != generation {
            return;
        }
        inner.notifications_loading = false;
        match result {
            Ok(states) => {
                let login = inner.login.clone();
                let events = inner.detector.detect(host, repo, &login, &states);
                for event in events.into_iter().rev() {
                    if !inner
                        .notifications
                        .iter()
                        .any(|existing| existing.id == event.id)
                    {
                        inner.notifications.insert(0, event);
                    }
                }
                if inner.notifications.len() > NOTIFICATION_MAX_EVENTS {
                    inner.notifications.truncate(NOTIFICATION_MAX_EVENTS);
                }
                inner.notifications_error = None;
                inner.notifications_updated_at = Some(Instant::now());
            }
            Err(err) => {
                inner.note_error(&err);
                inner.notifications_error = Some(format_api_error(&err));
            }
        }
        inner.bump();
    }

    /// 标记单条通知已读。
    pub fn mark_notification_read(self: &Arc<Self>, id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(event) = inner.notifications.iter_mut().find(|event| event.id == id) else {
            return false;
        };
        if event.read {
            return false;
        }
        event.read = true;
        inner.bump();
        true
    }

    /// 全部标记已读。
    pub fn mark_all_notifications_read(self: &Arc<Self>) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut changed = false;
        for event in &mut inner.notifications {
            if !event.read {
                event.read = true;
                changed = true;
            }
        }
        if changed {
            inner.bump();
        }
        changed
    }

    /// 清空通知列表（同时重置检测器基线，下一轮会重新提示当前高信号状态）。
    pub fn clear_notifications(self: &Arc<Self>) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let had = !inner.notifications.is_empty();
        inner.notifications.clear();
        inner.detector.reset();
        if had {
            inner.bump();
        }
        had
    }

    // ----- 分支清理（#68；删除必须用户显式确认） ----------------------------

    /// 首次打开分支清理视图时加载（已有数据或正在加载则跳过）。
    pub fn ensure_branch_cleanup_loaded(self: &Arc<Self>) -> bool {
        let need = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.cleanup.is_none() && !inner.cleanup_loading
        };
        if need {
            self.load_branch_cleanup()
        } else {
            false
        }
    }

    /// 重新加载分支清理视图（本地分支 + merged/open/closed PR 匹配）。
    pub fn load_branch_cleanup(self: &Arc<Self>) -> bool {
        let Some((api, _target)) = self.api_and_target() else {
            return false;
        };
        let generation = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.cleanup_generation += 1;
            inner.cleanup_loading = true;
            inner.cleanup_error = None;
            inner.bump();
            inner.cleanup_generation
        };
        let local_full_names = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .local_full_names
            .clone();
        let repo_path = self.repo_path.clone();
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-branch-cleanup".into())
            .spawn(move || {
                let result = load_branch_cleanup_data(&repo_path, api.as_ref(), &local_full_names);
                hub.finish_branch_cleanup(generation, result);
            });
        if let Err(err) = spawned {
            self.finish_branch_cleanup(generation, Err(format!("无法启动分支清理线程：{err}")));
            false
        } else {
            true
        }
    }

    fn finish_branch_cleanup(
        &self,
        generation: u64,
        result: Result<Vec<BranchCleanupItem>, String>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.cleanup_generation != generation {
            return;
        }
        inner.cleanup_loading = false;
        match result {
            Ok(items) => {
                if let Some(selected) = &inner.cleanup_selected
                    && !items.iter().any(|item| &item.branch == selected)
                {
                    inner.cleanup_selected = None;
                }
                inner.cleanup = Some(Arc::new(items));
                inner.cleanup_error = None;
            }
            Err(err) => {
                inner.cleanup_error = Some(err);
            }
        }
        inner.bump();
    }

    /// 选中分支清理视图中的一行（`None` 取消选择）。
    pub fn select_cleanup_branch(self: &Arc<Self>, branch: Option<&str>) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = branch.map(str::to_string);
        if inner.cleanup_selected == next {
            return false;
        }
        if let Some(name) = &next
            && !inner
                .cleanup
                .as_ref()
                .is_some_and(|items| items.iter().any(|item| &item.branch == name))
        {
            return false;
        }
        inner.cleanup_selected = next;
        inner.bump();
        true
    }

    /// 显式确认后删除本地分支（argv `git branch -d/-D -- <branch>`，绝不
    /// 自动删除；当前分支 / 受保护分支 / 非法分支名直接拒绝）。
    pub fn delete_local_branch(self: &Arc<Self>, branch: &str) -> bool {
        let item = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner
                .cleanup
                .as_ref()
                .and_then(|items| items.iter().find(|item| item.branch == branch).cloned())
        };
        let Some(item) = item else {
            return self.report_without_api(
                PrActionKind::DeleteLocalBranch,
                None,
                &format!("分支清理列表中没有分支 {branch}（请先刷新）"),
            );
        };
        let args = match confirm_branch_delete_args(&item, &[]) {
            Ok(args) => args,
            Err(message) => {
                return self.report_without_api(PrActionKind::DeleteLocalBranch, None, &message);
            }
        };
        let Some(generation) = self.begin_write() else {
            return false;
        };
        let repo_path = self.repo_path.clone();
        let branch_name = branch.to_string();
        let pr_number = item.pr_number();
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-branch-delete".into())
            .spawn(move || {
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let token = CancelToken::new();
                let outcome = run_git_bounded(
                    &repo_path,
                    &arg_refs,
                    &token,
                    BRANCH_CLEANUP_GIT_BUDGET,
                    BRANCH_CLEANUP_GIT_MAX_BYTES,
                );
                match outcome {
                    Ok((out, _truncated)) => {
                        let stdout = String::from_utf8_lossy(&out).trim().to_string();
                        let message = if stdout.is_empty() {
                            format!("已删除本地分支 {branch_name}（git {}）", args.join(" "))
                        } else {
                            format!("已删除本地分支 {branch_name}：{stdout}")
                        };
                        {
                            let mut inner = hub
                                .inner
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if inner.write_generation == generation {
                                let items =
                                    inner.cleanup.as_ref().map(|cleanup| (**cleanup).clone());
                                if let Some(mut items) = items {
                                    items.retain(|item| item.branch != branch_name);
                                    inner.cleanup = Some(Arc::new(items));
                                }
                                if inner.cleanup_selected.as_deref() == Some(branch_name.as_str()) {
                                    inner.cleanup_selected = None;
                                }
                            }
                        }
                        let report = PrActionReport {
                            action: PrActionKind::DeleteLocalBranch,
                            success: true,
                            message,
                            error_kind: None,
                            pr_number,
                        };
                        hub.finish_write(generation, report, None, false);
                    }
                    Err(err) => {
                        let report = PrActionReport {
                            action: PrActionKind::DeleteLocalBranch,
                            success: false,
                            message: format!("删除本地分支 {branch_name} 失败：{err}"),
                            error_kind: None,
                            pr_number,
                        };
                        hub.finish_write(generation, report, None, false);
                    }
                }
            });
        if let Err(err) = spawned {
            let report = PrActionReport {
                action: PrActionKind::DeleteLocalBranch,
                success: false,
                message: format!("无法启动删除分支线程：{err}"),
                error_kind: None,
                pr_number,
            };
            self.finish_write(generation, report, None, false);
            false
        } else {
            true
        }
    }

    /// 检出 PR 到本地分支 `pr-<N>`（`options.worktree_path = Some` 时打开
    /// 到 worktree，不污染当前工作区）；后台线程执行 git。
    pub fn checkout_pr(self: &Arc<Self>, number: u64, options: PrCheckoutOptions) -> bool {
        let action = if options.is_worktree() {
            PrActionKind::OpenWorktree
        } else {
            PrActionKind::Checkout
        };
        let remote_name = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &inner.phase {
                PrPhase::Ready { remote_name, .. } => Some(remote_name.clone()),
                _ => None,
            }
        };
        let Some(remote_name) = remote_name else {
            return self.report_without_api(
                action,
                Some(number),
                "无法 checkout：未检测到可用的 GitHub remote",
            );
        };
        let Some(generation) = self.begin_write() else {
            return false;
        };
        let repo_path = self.repo_path.clone();
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-checkout".into())
            .spawn(
                move || match perform_pr_checkout(&repo_path, &remote_name, number, &options) {
                    Ok(outcome) => {
                        let message = match &outcome.worktree_path {
                            Some(path) => format!(
                                "已在 worktree 打开 PR #{}：{}（分支 {}{}）",
                                number,
                                path.display(),
                                outcome.branch,
                                if outcome.updated_existing {
                                    "，已快进更新"
                                } else {
                                    ""
                                }
                            ),
                            None => format!(
                                "已检出 PR #{} 到本地分支 {}{}",
                                number,
                                outcome.branch,
                                if outcome.updated_existing {
                                    "（已快进更新）"
                                } else {
                                    ""
                                }
                            ),
                        };
                        {
                            let mut inner = hub
                                .inner
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if inner.write_generation == generation {
                                inner.checkout_result = Some(Arc::new(outcome));
                            }
                        }
                        let report = PrActionReport {
                            action,
                            success: true,
                            message,
                            error_kind: None,
                            pr_number: Some(number),
                        };
                        hub.finish_write(generation, report, None, true);
                    }
                    Err(err) => {
                        let report = PrActionReport {
                            action,
                            success: false,
                            message: err.to_string(),
                            error_kind: None,
                            pr_number: Some(number),
                        };
                        hub.finish_write(generation, report, None, false);
                    }
                },
            );
        if let Err(err) = spawned {
            let report = PrActionReport {
                action,
                success: false,
                message: format!("无法启动 checkout 线程：{err}"),
                error_kind: None,
                pr_number: Some(number),
            };
            self.finish_write(generation, report, None, false);
            false
        } else {
            true
        }
    }

    fn begin_selection(self: &Arc<Self>, number: u64) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.selected = Some(number);
        inner.detail = None;
        inner.checks = None;
        inner.diff = None;
        inner.detail_error = None;
        inner.checks_error = None;
        inner.diff_error = None;
        inner.detail_loading = true;
        inner.checks_loading = true;
        inner.diff_loading = true;
        inner.detail_generation += 1;
        inner.diff_generation += 1;
        inner.bump();
    }

    /// 自动刷新（限频 + rate limit 退避）；由面板泵周期调用。
    pub fn maybe_auto_refresh(self: &Arc<Self>) -> bool {
        let trigger = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let blocked = inner.options.auto_refresh.is_zero()
                || inner.initializing
                || inner.api.is_none()
                || inner.target.is_none()
                || inner.list_loading
                || inner.branch_loading
                || inner.detail_loading
                || inner.checks_loading
                || inner.diff_loading
                || inner
                    .rate_limited_until
                    .is_some_and(|until| Instant::now() < until);
            if blocked {
                false
            } else {
                let due = inner
                    .last_auto_refresh
                    .is_none_or(|last| last.elapsed() >= inner.options.auto_refresh);
                if due {
                    inner.last_auto_refresh = Some(Instant::now());
                }
                due
            }
        };
        if trigger {
            self.refresh_all();
        }
        trigger
    }

    fn api_and_target(&self) -> Option<(Arc<dyn PrApi>, GitHubRemote)> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some((Arc::clone(inner.api.as_ref()?), inner.target.clone()?))
    }

    // ----- 初始化（remote / keychain） --------------------------------------

    fn spawn_init(self: &Arc<Self>) {
        let (generation, repo_path, configured_host, token_store, api_factory, options) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.initializing {
                return;
            }
            inner.initializing = true;
            inner.phase = PrPhase::Initializing;
            inner.api = None;
            inner.target = None;
            inner.init_generation += 1;
            inner.bump();
            (
                inner.init_generation,
                self.repo_path.clone(),
                inner.configured_host.clone(),
                Arc::clone(&self.token_store),
                self.api_factory.clone(),
                inner.options.clone(),
            )
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-init".into())
            .spawn(move || {
                let result = init_pr_backend(
                    &repo_path,
                    &configured_host,
                    &token_store,
                    api_factory,
                    &options,
                );
                hub.finish_init(generation, result);
            });
        if let Err(err) = spawned {
            self.finish_init(
                generation,
                Err(PrPhase::Error(format!("无法启动 PR 初始化线程：{err}"))),
            );
        }
    }

    fn finish_init(
        self: &Arc<Self>,
        generation: u64,
        result: Result<(DetectedRepo, Arc<dyn PrApi>), PrPhase>,
    ) {
        let ready = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.init_generation != generation {
                return;
            }
            inner.initializing = false;
            match result {
                Ok((detected, api)) => {
                    let target = detected.target;
                    inner.phase = PrPhase::Ready {
                        host: target.host.name.clone(),
                        full_name: target.full_name(),
                        remote_name: detected.remote_name.clone(),
                    };
                    inner.api = Some(api);
                    inner.target = Some(target);
                    inner.local_full_names = detected.local_full_names;
                    inner.bump();
                    true
                }
                Err(phase) => {
                    inner.phase = phase;
                    inner.api = None;
                    inner.target = None;
                    inner.list = Arc::new(Vec::new());
                    inner.list_loading = false;
                    inner.list_error = None;
                    inner.branch_loading = false;
                    inner.branch_prs = Arc::new(HashMap::new());
                    inner.branch_error = None;
                    inner.bump();
                    false
                }
            }
        };
        if ready {
            self.start_list_refresh();
            self.start_branch_refresh();
        }
    }

    // ----- PR 列表 ----------------------------------------------------------

    fn start_list_refresh(self: &Arc<Self>) {
        let Some((api, _target)) = self.api_and_target() else {
            return;
        };
        let (generation, filter) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.list_generation += 1;
            inner.list_loading = true;
            inner.list_error = None;
            inner.bump();
            (inner.list_generation, inner.list_filter)
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-list".into())
            .spawn(move || {
                let result = api.list_pull_requests(filter);
                hub.finish_list(generation, result);
            });
        if let Err(err) = spawned {
            self.finish_list(
                generation,
                Err(GitHubError::Network(format!("无法启动 PR 列表线程：{err}"))),
            );
        }
    }

    fn finish_list(&self, generation: u64, result: Result<Vec<PullRequest>, GitHubError>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.list_generation != generation {
            return;
        }
        inner.list_loading = false;
        match result {
            Ok(items) => {
                inner.list = Arc::new(items);
                inner.list_error = None;
                inner.list_updated_at = Some(Instant::now());
            }
            Err(err) => {
                inner.note_error(&err);
                inner.list_error = Some(format_api_error(&err));
            }
        }
        inner.bump();
    }

    // ----- 分支 ↔ PR 关联 ----------------------------------------------------

    fn start_branch_refresh(self: &Arc<Self>) {
        let Some((api, _target)) = self.api_and_target() else {
            return;
        };
        let (generation, local_full_names) = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.branch_generation += 1;
            inner.branch_loading = true;
            inner.branch_error = None;
            inner.bump();
            (inner.branch_generation, inner.local_full_names.clone())
        };
        let engine = Arc::clone(&self.engine);
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-branch".into())
            .spawn(move || {
                let branch = match engine.list_refs() {
                    Ok(refs) => refs
                        .into_iter()
                        .find(|info| info.kind == RefKind::LocalBranch && info.is_head)
                        .map(|info| info.name),
                    Err(err) => {
                        hub.finish_branch(
                            generation,
                            None,
                            Err(GitHubError::Network(format!("读取 refs 失败：{err}"))),
                        );
                        return;
                    }
                };
                let result = match &branch {
                    None => Ok(HashMap::new()),
                    Some(branch) => match api.pull_requests_for_branch(branch) {
                        Ok(prs) => {
                            let mut matched: Vec<PullRequest> = prs
                                .into_iter()
                                .filter(|pr| match_pr_to_branch(pr, branch, &local_full_names))
                                .collect();
                            sort_branch_prs(&mut matched);
                            let mut map = HashMap::new();
                            if !matched.is_empty() {
                                map.insert(branch.clone(), matched);
                            }
                            Ok(map)
                        }
                        Err(err) => Err(err),
                    },
                };
                hub.finish_branch(generation, branch, result);
            });
        if let Err(err) = spawned {
            self.finish_branch(
                generation,
                None,
                Err(GitHubError::Network(format!("无法启动分支 PR 线程：{err}"))),
            );
        }
    }

    fn finish_branch(
        &self,
        generation: u64,
        branch: Option<String>,
        result: Result<HashMap<String, Vec<PullRequest>>, GitHubError>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.branch_generation != generation {
            return;
        }
        inner.branch_loading = false;
        inner.current_branch = branch;
        match result {
            Ok(map) => {
                inner.branch_prs = Arc::new(map);
                inner.branch_error = None;
            }
            Err(err) => {
                inner.note_error(&err);
                inner.branch_error = Some(format_api_error(&err));
                inner.branch_prs = Arc::new(HashMap::new());
            }
        }
        inner.bump();
    }

    // ----- PR 详情 + checks --------------------------------------------------

    fn spawn_detail_and_checks(self: &Arc<Self>, number: u64) {
        let Some((api, _target)) = self.api_and_target() else {
            return;
        };
        let generation = {
            self.inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .detail_generation
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-detail".into())
            .spawn(move || match api.pull_request_detail(number) {
                Ok(detail) => {
                    let head_sha = detail
                        .pull
                        .head
                        .as_ref()
                        .map(|head| head.sha.clone())
                        .unwrap_or_default();
                    hub.finish_detail(generation, number, Ok(detail));
                    if head_sha.is_empty() {
                        hub.finish_checks(generation, number, Ok(None));
                    } else {
                        let checks = api.pull_request_checks(&head_sha);
                        hub.finish_checks(generation, number, checks.map(Some));
                    }
                }
                Err(err) => {
                    hub.finish_detail(generation, number, Err(err.clone()));
                    hub.finish_checks(generation, number, Err(err));
                }
            });
        if let Err(err) = spawned {
            let err = GitHubError::Network(format!("无法启动 PR 详情线程：{err}"));
            self.finish_detail(generation, number, Err(err.clone()));
            self.finish_checks(generation, number, Err(err));
        }
    }

    fn finish_detail(
        &self,
        generation: u64,
        number: u64,
        result: Result<PullRequestDetail, GitHubError>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.detail_generation != generation || inner.selected != Some(number) {
            return;
        }
        inner.detail_loading = false;
        match result {
            Ok(detail) => {
                inner.detail = Some(Arc::new(detail));
                inner.detail_error = None;
            }
            Err(err) => {
                inner.note_error(&err);
                inner.detail_error = Some(format_api_error(&err));
            }
        }
        inner.bump();
    }

    fn finish_checks(
        &self,
        generation: u64,
        number: u64,
        result: Result<Option<CheckStatus>, GitHubError>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.detail_generation != generation || inner.selected != Some(number) {
            return;
        }
        inner.checks_loading = false;
        match result {
            Ok(Some(checks)) => {
                inner.checks = Some(Arc::new(checks));
                inner.checks_error = None;
            }
            Ok(None) => {
                inner.checks = None;
                inner.checks_error = None;
            }
            Err(err) => {
                inner.note_error(&err);
                inner.checks_error = Some(format_api_error(&err));
            }
        }
        inner.bump();
    }

    // ----- PR diff -----------------------------------------------------------

    fn spawn_diff(self: &Arc<Self>, number: u64) {
        let Some((api, _target)) = self.api_and_target() else {
            return;
        };
        let (generation, max_patch_bytes) = {
            let inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (inner.diff_generation, inner.options.max_patch_bytes)
        };
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-pr-diff".into())
            .spawn(move || match api.pull_request_files(number) {
                Ok(files_result) => {
                    let data = build_pr_diff_data(files_result, max_patch_bytes);
                    hub.finish_diff(generation, number, Ok(data));
                }
                Err(err) => hub.finish_diff(generation, number, Err(err)),
            });
        if let Err(err) = spawned {
            self.finish_diff(
                generation,
                number,
                Err(GitHubError::Network(format!(
                    "无法启动 PR diff 线程：{err}"
                ))),
            );
        }
    }

    fn finish_diff(&self, generation: u64, number: u64, result: Result<PrDiffData, GitHubError>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.diff_generation != generation || inner.selected != Some(number) {
            return;
        }
        inner.diff_loading = false;
        match result {
            Ok(data) => {
                inner.diff = Some(Arc::new(data));
                inner.diff_error = None;
            }
            Err(err) => {
                inner.note_error(&err);
                inner.diff_error = Some(format_api_error(&err));
            }
        }
        inner.bump();
    }
}

// ---------------------------------------------------------------------------
// 分支清理：本地分支采集（git argv，后台线程） + PR 匹配
// ---------------------------------------------------------------------------

fn git_stdout_bounded(repo_path: &Path, args: &[&str]) -> Result<String, String> {
    let token = CancelToken::new();
    let (out, truncated) = run_git_bounded(
        repo_path,
        args,
        &token,
        BRANCH_CLEANUP_GIT_BUDGET,
        BRANCH_CLEANUP_GIT_MAX_BYTES,
    )
    .map_err(|err| format!("git {} 失败：{err}", args.join(" ")))?;
    if truncated {
        return Err(format!("git {} 输出被截断", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// 探测 base 分支：优先 `refs/remotes/origin/HEAD` 指向的分支，其次本地
/// `main` / `master`；都没有时返回 None（不做本地已合并判定）。
fn detect_base_branch(repo_path: &Path) -> Option<String> {
    if let Ok(out) = git_stdout_bounded(
        repo_path,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let trimmed = out.trim();
        if let Some(name) = trimmed.strip_prefix("origin/")
            && !name.is_empty()
        {
            return Some(name.to_string());
        }
    }
    let out = git_stdout_bounded(
        repo_path,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .ok()?;
    let names: Vec<&str> = out.lines().map(str::trim).collect();
    for candidate in ["main", "master"] {
        if names.contains(&candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

/// 读取本地分支信息（当前分支、合并进 base 的分支、upstream 与时间）。
pub fn read_local_branches(repo_path: &Path) -> Result<Vec<LocalBranchInfo>, String> {
    let current = git_stdout_bounded(repo_path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|branch| !branch.is_empty());
    let merged: std::collections::HashSet<String> = match detect_base_branch(repo_path) {
        Some(base) => git_stdout_bounded(
            repo_path,
            &[
                "branch",
                "--merged",
                base.as_str(),
                "--format=%(refname:short)",
            ],
        )
        .map(|out| {
            out.lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect()
        })
        .unwrap_or_default(),
        None => std::collections::HashSet::new(),
    };
    let output = git_stdout_bounded(
        repo_path,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(objectname)\t%(upstream:short)\t%(committerdate:unix)",
            "refs/heads",
        ],
    )?;
    let mut branches = Vec::new();
    for line in output.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, '\t');
        let name = parts.next().unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        let sha = parts.next().unwrap_or("").trim().to_string();
        let upstream = parts
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let last_commit_time = parts
            .next()
            .and_then(|value| value.trim().parse::<i64>().ok());
        branches.push(LocalBranchInfo {
            is_current: current.as_deref() == Some(name.as_str()),
            merged_into_base: merged.contains(&name),
            name,
            sha,
            upstream,
            last_commit_time,
        });
    }
    branches.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(branches)
}

fn load_branch_cleanup_data(
    repo_path: &Path,
    api: &dyn PrApi,
    local_full_names: &[String],
) -> Result<Vec<BranchCleanupItem>, String> {
    let branches = read_local_branches(repo_path)?;
    let mut prs = Vec::new();
    for filter in [PrFilter::Merged, PrFilter::Open, PrFilter::Closed] {
        let batch = api
            .list_pull_requests(filter)
            .map_err(|err| format_api_error(&err))?;
        prs.extend(batch);
    }
    Ok(build_branch_cleanup(&branches, &prs, local_full_names, &[]))
}

fn init_pr_backend(
    repo_path: &Path,
    configured_host: &str,
    token_store: &Arc<dyn TokenStore>,
    api_factory: Option<PrApiFactory>,
    options: &PrOptions,
) -> Result<(DetectedRepo, Arc<dyn PrApi>), PrPhase> {
    let output = match read_git_remotes(repo_path) {
        Ok(output) => output,
        Err(err) => {
            return Err(PrPhase::NoGithubRemote { detail: err });
        }
    };
    let entries = parse_git_remote_output(&output);
    let Some(detected) = select_pr_repo(&entries, Some(configured_host)) else {
        let detail = if entries.is_empty() {
            "当前仓库没有配置 git remote".to_string()
        } else {
            format!(
                "当前仓库的 remote 未指向 GitHub（已见：{}）",
                entries
                    .iter()
                    .map(|entry| entry.url.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        return Err(PrPhase::NoGithubRemote { detail });
    };
    let target = detected.target.clone();
    let token = match github::load_host_token(token_store.as_ref(), &target.host) {
        Ok(Some(token)) => token,
        Ok(None) => {
            return Err(PrPhase::NotConnected {
                host: target.host.name.clone(),
            });
        }
        Err(err) => return Err(PrPhase::Error(format!("读取 keychain token 失败：{err}"))),
    };
    let api = match api_factory {
        Some(factory) => factory(target.host.clone(), token)
            .map_err(|err| PrPhase::Error(format_api_error(&err)))?,
        None => {
            let client = GitHubClient::with_token(target.host.clone(), token)
                .map_err(|err| PrPhase::Error(format_api_error(&err)))?;
            Arc::new(GitHubPrApi::new(
                client,
                target.owner.clone(),
                target.repo.clone(),
                options.files_max_pages,
            ))
        }
    };
    Ok((detected, api))
}

#[cfg(test)]
mod tests {
    use super::*;
    use github::{Label, PrFilter, RepositoryRef, User};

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
        state: &str,
        draft: bool,
        merged: bool,
        head_branch: &str,
        head_repo: &str,
        base_repo: &str,
    ) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR #{number}"),
            state: state.to_string(),
            draft,
            merged,
            merged_at: merged.then(|| "2027-01-02T03:04:05Z".to_string()),
            user: Some(User {
                login: "author".to_string(),
                ..User::default()
            }),
            head: Some(BranchRef {
                ref_name: head_branch.to_string(),
                sha: "headsha".to_string(),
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
            body: Some(format!("body {number}")),
            created_at: None,
            updated_at: Some(format!("2027-01-0{}T00:00:00Z", number % 9 + 1)),
            labels: vec![Label {
                name: "area:ui".to_string(),
                ..Label::default()
            }],
            comments: 3,
            review_comments: 1,
        }
    }

    #[test]
    fn remote_url_parsing_covers_github_and_ghe_forms() {
        let cases = [
            (
                "https://github.com/ShiningRay/bosk.git",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "https://github.com/ShiningRay/bosk",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "https://user@github.com/ShiningRay/bosk/",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "git@github.com:ShiningRay/bosk.git",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "ssh://git@github.com/ShiningRay/bosk.git",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "git://github.com/ShiningRay/bosk.git",
                "ShiningRay",
                "bosk",
                "github.com",
            ),
            (
                "https://ghe.example.com/team/repo.git",
                "team",
                "repo",
                "ghe.example.com",
            ),
            (
                "git@ghe.example.com:team/repo.git",
                "team",
                "repo",
                "ghe.example.com",
            ),
            (
                "https://github.company.com/team/repo.git",
                "team",
                "repo",
                "github.company.com",
            ),
        ];
        for (url, owner, repo, host) in cases {
            let parsed = parse_github_remote_url(url, Some("ghe.example.com"))
                .unwrap_or_else(|| panic!("failed to parse {url}"));
            assert_eq!(parsed.owner, owner, "{url}");
            assert_eq!(parsed.repo, repo, "{url}");
            assert_eq!(parsed.host.name, host, "{url}");
        }
        // 自定义 GHE 主机名通过配置识别。
        let custom = parse_github_remote_url(
            "https://git.mycorp.internal/a/b.git",
            Some("git.mycorp.internal"),
        )
        .unwrap();
        assert_eq!(custom.host.name, "git.mycorp.internal");
        assert!(custom.host.is_enterprise);
        // 非 GitHub / 本地路径忽略。
        for url in [
            "https://gitlab.com/team/repo.git",
            "git@bitbucket.org:team/repo.git",
            "https://git.mycorp.internal/a/b.git",
            "/tmp/local/repo",
            "C:\\repos\\local",
            "file:///tmp/repo",
            "",
            "not a url",
        ] {
            assert!(
                parse_github_remote_url(url, Some("ghe.example.com")).is_none(),
                "should reject {url}"
            );
        }
    }

    #[test]
    fn remote_selection_prefers_upstream_for_fork_workspace() {
        let output = "\
origin\thttps://github.com/contributor/bosk.git (fetch)
origin\thttps://github.com/contributor/bosk.git (push)
upstream\thttps://github.com/ShiningRay/bosk.git (fetch)
upstream\thttps://github.com/ShiningRay/bosk.git (push)
mirror\tgit@gitlab.com:someone/bosk.git (fetch)
";
        let entries = parse_git_remote_output(output);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "origin");
        assert_eq!(entries[1].name, "upstream");
        let detected = select_pr_repo(&entries, Some("github.com")).unwrap();
        assert_eq!(detected.remote_name, "upstream");
        assert_eq!(detected.target.full_name(), "ShiningRay/bosk");
        assert_eq!(
            detected.local_full_names,
            vec![
                "contributor/bosk".to_string(),
                "ShiningRay/bosk".to_string()
            ]
        );

        // 只有 origin 时选 origin；无 GitHub remote 返回 None。
        let only_origin =
            parse_git_remote_output("origin\thttps://github.com/ShiningRay/bosk.git (fetch)");
        let detected = select_pr_repo(&only_origin, None).unwrap();
        assert_eq!(detected.remote_name, "origin");
        assert_eq!(detected.target.full_name(), "ShiningRay/bosk");
        let none = parse_git_remote_output("origin\t/tmp/repo (fetch)");
        assert!(select_pr_repo(&none, None).is_none());
        assert!(select_pr_repo(&[], None).is_none());
    }

    #[test]
    fn display_state_and_fork_detection() {
        let open = make_pr(1, "open", false, false, "b", "o/r", "o/r");
        let draft = make_pr(2, "open", true, false, "b", "o/r", "o/r");
        let merged = make_pr(3, "closed", false, true, "b", "o/r", "o/r");
        let closed = make_pr(4, "closed", false, false, "b", "o/r", "o/r");
        assert_eq!(pr_display_state(&open), PrDisplayState::Open);
        assert_eq!(pr_display_state(&draft), PrDisplayState::Draft);
        assert_eq!(pr_display_state(&merged), PrDisplayState::Merged);
        assert_eq!(pr_display_state(&closed), PrDisplayState::Closed);
        assert_eq!(PrDisplayState::Open.icon(), "●");
        assert_ne!(
            PrDisplayState::Open.color_u32(),
            PrDisplayState::Closed.color_u32()
        );
        assert!(PrFilter::Open.matches(&open));
        assert!(PrFilter::Open.matches(&draft));
        assert!(!PrFilter::Draft.matches(&open));
        assert!(PrFilter::Draft.matches(&draft));
        assert!(PrFilter::Merged.matches(&merged));
        assert!(!PrFilter::Closed.matches(&merged));
        assert!(PrFilter::Closed.matches(&closed));

        let fork = make_pr(
            5,
            "open",
            false,
            false,
            "feature/fork",
            "contributor/bosk",
            "ShiningRay/bosk",
        );
        assert!(is_fork_pr(&fork));
        assert!(!is_fork_pr(&open));
        assert_eq!(pr_head_label(&fork), "contributor/bosk:feature/fork");
        assert_eq!(pr_base_label(&fork), "ShiningRay/bosk:main");
    }

    #[test]
    fn branch_matching_handles_fork_and_same_name_branches() {
        let same_repo = make_pr(
            1,
            "open",
            false,
            false,
            "feature/x",
            "ShiningRay/bosk",
            "ShiningRay/bosk",
        );
        let fork = make_pr(
            2,
            "open",
            false,
            false,
            "feature/x",
            "contributor/bosk",
            "ShiningRay/bosk",
        );
        let local_base = vec!["ShiningRay/bosk".to_string()];
        // base 仓库本地分支只匹配同仓 PR，不误匹配 fork 同名分支 PR。
        assert!(match_pr_to_branch(&same_repo, "feature/x", &local_base));
        assert!(!match_pr_to_branch(&fork, "feature/x", &local_base));
        assert!(!match_pr_to_branch(&same_repo, "other", &local_base));
        // fork 工作副本（origin=contributor/bosk，upstream=ShiningRay/bosk）
        // 同时拥有两个仓库身份：fork PR 匹配成功。
        let local_fork = vec![
            "contributor/bosk".to_string(),
            "ShiningRay/bosk".to_string(),
        ];
        assert!(match_pr_to_branch(&fork, "feature/x", &local_fork));
        assert!(match_pr_to_branch(&same_repo, "feature/x", &local_fork));

        // head repo 被删除（repo=None）时按 label owner 回退匹配。
        let mut deleted_fork = fork.clone();
        deleted_fork.head.as_mut().unwrap().repo = None;
        assert!(!match_pr_to_branch(&deleted_fork, "feature/x", &local_base));
        assert!(match_pr_to_branch(&deleted_fork, "feature/x", &local_fork));

        // 排序：open 在前、merged 次之、closed 最后。
        let mut prs = vec![
            make_pr(10, "closed", false, false, "b", "o/r", "o/r"),
            make_pr(11, "closed", false, true, "b", "o/r", "o/r"),
            make_pr(12, "open", true, false, "b", "o/r", "o/r"),
            make_pr(13, "open", false, false, "b", "o/r", "o/r"),
        ];
        sort_branch_prs(&mut prs);
        let order: Vec<u64> = prs.iter().map(|pr| pr.number).collect();
        assert_eq!(
            order[0..2]
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>(),
            [12, 13].into_iter().collect()
        );
        assert_eq!(order[2], 11);
        assert_eq!(order[3], 10);
    }

    #[test]
    fn updated_at_formatting() {
        assert_eq!(
            format_updated_at(Some("2027-01-02T04:05:06Z")),
            "2027-01-02 04:05"
        );
        assert_eq!(format_updated_at(Some("2027-01-02")), "2027-01-02");
        assert_eq!(format_updated_at(None), "—");
        assert_eq!(format_updated_at(Some("")), "—");
    }

    #[test]
    fn build_pr_patch_emits_standard_unified_diff_and_degrades_over_cap() {
        let files = vec![
            PullRequestFile {
                filename: "src/new.rs".to_string(),
                status: "added".to_string(),
                additions: 2,
                deletions: 0,
                changes: 2,
                patch: Some("@@ -0,0 +1,2 @@\n+fn a() {}\n+fn b() {}".to_string()),
                ..PullRequestFile::default()
            },
            PullRequestFile {
                filename: "src/old.rs".to_string(),
                status: "removed".to_string(),
                additions: 0,
                deletions: 1,
                changes: 1,
                patch: Some("@@ -1 +0,0 @@\n-gone\n".to_string()),
                ..PullRequestFile::default()
            },
            PullRequestFile {
                filename: "README.md".to_string(),
                status: "renamed".to_string(),
                previous_filename: Some("readme.md".to_string()),
                additions: 1,
                deletions: 1,
                changes: 2,
                patch: Some("@@ -1 +1 @@\n-old\n+new\n".to_string()),
                ..PullRequestFile::default()
            },
            PullRequestFile {
                filename: "logo.png".to_string(),
                status: "added".to_string(),
                patch: None,
                ..PullRequestFile::default()
            },
        ];
        let build = build_pr_patch(&files, 1024 * 1024);
        assert_eq!(build.included_files, 3);
        assert_eq!(build.skipped_files, 1);
        assert!(!build.truncated);
        assert!(build.text.contains("diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@"));
        assert!(build.text.contains("diff --git a/src/old.rs b/src/old.rs\ndeleted file mode 100644\n--- a/src/old.rs\n+++ /dev/null\n"));
        assert!(build.text.contains("diff --git a/readme.md b/README.md\nrename from readme.md\nrename to README.md\n--- a/readme.md\n+++ b/README.md\n"));

        // diff-core + GPUI Kit 双解析成功（复用 diff 渲染前提）。
        let parsed = ParsedPatch::parse(&build.text).expect("synthetic patch parses");
        assert_eq!(parsed.file_count(), 3);
        assert!(!parsed.plain_lines);

        // 小上限：只纳入能放下的文件并标记 truncated。
        let capped = build_pr_patch(&files, 140);
        assert!(capped.truncated);
        assert_eq!(capped.included_files, 1);
        assert_eq!(capped.skipped_files, 3);
        assert!(capped.text.len() <= 140);

        // 全部无 patch → 空文本。
        let no_patch = vec![files[3].clone()];
        let empty = build_pr_patch(&no_patch, 1024);
        assert!(empty.text.is_empty());
        assert_eq!((empty.included_files, empty.skipped_files), (0, 1));
        assert!(!empty.truncated);
    }

    #[test]
    fn build_pr_diff_data_reports_degrade_notice() {
        let files = vec![
            PullRequestFile {
                filename: "a.rs".to_string(),
                status: "modified".to_string(),
                additions: 1,
                deletions: 1,
                changes: 2,
                patch: Some("@@ -1 +1 @@\n-a\n+b\n".to_string()),
                ..PullRequestFile::default()
            },
            PullRequestFile {
                filename: "big.bin".to_string(),
                status: "added".to_string(),
                patch: None,
                ..PullRequestFile::default()
            },
        ];
        let data = build_pr_diff_data(
            PullRequestFiles {
                files: files.clone(),
                truncated: false,
            },
            4096,
        );
        assert!(data.parsed.is_some());
        assert_eq!(data.included_files, 1);
        assert_eq!(data.skipped_files, 1);
        assert!(
            data.notice
                .as_deref()
                .unwrap_or("")
                .contains("没有文本 patch")
        );

        let degraded = build_pr_diff_data(
            PullRequestFiles {
                files,
                truncated: true,
            },
            10,
        );
        assert!(degraded.patch_truncated);
        assert!(degraded.parsed.is_none());
        assert!(degraded.notice.as_deref().unwrap_or("").contains("已降级"));
    }
}
