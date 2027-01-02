//! 高信号通知（issue #68 / docs/plan.md §10.14 P3）。
//!
//! # 范围
//! - 通知事件模型 [`NotificationEvent`] / [`NotificationKind`]：review requested、
//!   approved、changes requested、checks failed；
//! - 状态检测器 [`NotificationDetector`]：轮询关注仓库的 open PR 状态快照
//!   （[`PrWatchState`]，由 GraphQL [`GitHubClient::get_watched_pull_requests`]
//!   拉取），比较前后快照只产出「新增」的高信号事件，重复轮询不刷屏；
//! - GraphQL 查询一次返回 open PR 的 requested reviewers、reviews 与集合 checks
//!   状态（`statusCheckRollup`），分页上限避免打满 rate limit。
//!
//! # 限频与不刷屏
//! - 检测器只比较相邻两次快照：已在上一快照出现且未变化的信号不重复通知；
//! - PR 从 open 列表消失（合并/关闭）后其状态被清除；checks 失败 → 成功 →
//!   再次失败会重新通知；
//! - 轮询间隔由调用方（UI Hub）控制，本模块不发请求（除显式调用
//!   [`GitHubClient::get_watched_pull_requests`]）。

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::client::GitHubClient;
use crate::error::GitHubError;
use crate::models::CheckState;

/// 关注仓库 open PR 的每页拉取数量。
pub const WATCH_PR_PAGE_SIZE: usize = 100;
/// 关注仓库 open PR 最大分页数（上限 300 条）。
pub const WATCH_PR_MAX_PAGES: usize = 3;

/// 高信号通知类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    ReviewRequested,
    Approved,
    ChangesRequested,
    ChecksFailed,
}

impl NotificationKind {
    pub const ALL: [NotificationKind; 4] = [
        Self::ReviewRequested,
        Self::Approved,
        Self::ChangesRequested,
        Self::ChecksFailed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewRequested => "review_requested",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::ChecksFailed => "checks_failed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ReviewRequested => "请求 Review",
            Self::Approved => "已批准",
            Self::ChangesRequested => "要求修改",
            Self::ChecksFailed => "Checks 失败",
        }
    }

    /// 图标（无图标字体依赖的 Unicode 字形）。
    pub fn icon(self) -> &'static str {
        match self {
            Self::ReviewRequested => "◉",
            Self::Approved => "✓",
            Self::ChangesRequested => "✎",
            Self::ChecksFailed => "✕",
        }
    }

    /// 展示/排序优先级（数值越小越靠前）。
    pub fn sort_key(self) -> u8 {
        match self {
            Self::ReviewRequested => 0,
            Self::Approved => 1,
            Self::ChangesRequested => 2,
            Self::ChecksFailed => 3,
        }
    }
}

/// 单条应用内通知事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEvent {
    /// 稳定去重 ID（repo + PR + kind + actor/head）。
    pub id: String,
    pub kind: NotificationKind,
    /// GitHub host 名（`github.com` 或 GHE 主机名）。
    pub host: String,
    /// `owner/repo`。
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub branch: Option<String>,
    pub html_url: String,
    /// 触发者（reviewer / PR 作者；checks failed 为 None）。
    pub actor: Option<String>,
    pub detail: String,
    pub created_at: Option<String>,
    #[serde(default)]
    pub read: bool,
}

impl NotificationEvent {
    pub fn mark_read(&mut self) {
        self.read = true;
    }

    /// 一行摘要（通知中心 / 测试断言用）。
    pub fn summary(&self) -> String {
        let branch = self
            .branch
            .as_deref()
            .map(|branch| format!(" · {branch}"))
            .unwrap_or_default();
        let title = if self.title.is_empty() {
            String::new()
        } else {
            format!(" {}", self.title)
        };
        format!(
            "[{}] {}#{}{title} — {}{branch}",
            self.kind.label(),
            self.repo,
            self.number,
            self.detail
        )
    }
}

/// Review 结论（GraphQL `PullRequestReview.state` 归一化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

impl ReviewVerdict {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "APPROVED" => Self::Approved,
            "CHANGES_REQUESTED" => Self::ChangesRequested,
            "COMMENTED" => Self::Commented,
            "DISMISSED" => Self::Dismissed,
            "PENDING" => Self::Pending,
            _ => Self::Commented,
        }
    }
}

/// 单条 review 信号（reviewer + 结论）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSignal {
    pub reviewer: String,
    pub verdict: ReviewVerdict,
}

/// 关注仓库中一个 open PR 的轮询快照。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrWatchState {
    pub number: u64,
    pub title: String,
    pub html_url: String,
    /// `open` / `closed`（小写）。
    pub state: String,
    pub draft: bool,
    pub merged: bool,
    pub author: Option<String>,
    pub head_ref: Option<String>,
    pub head_sha: Option<String>,
    /// 当前被请求 review 的 reviewer login 列表。
    pub requested_reviewers: Vec<String>,
    /// review 列表（按提交顺序，后面覆盖前面 → 可归约出每位 reviewer 的最新结论）。
    pub reviews: Vec<ReviewSignal>,
    /// 集合 checks 状态（`statusCheckRollup.state`；无 checks 为 None）。
    pub checks_state: Option<CheckState>,
    pub updated_at: Option<String>,
}

impl PrWatchState {
    /// 是否仍是 open 且未合并（合并/关闭后不再产生通知）。
    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open") && !self.merged
    }

    /// 每位 reviewer 的最新 review 结论（列表顺序即时间顺序，后者覆盖前者）。
    pub fn latest_verdicts(&self) -> BTreeMap<String, (String, ReviewVerdict)> {
        let mut latest = BTreeMap::new();
        for review in &self.reviews {
            let reviewer = review.reviewer.trim();
            if reviewer.is_empty() {
                continue;
            }
            latest.insert(
                reviewer.to_ascii_lowercase(),
                (reviewer.to_string(), review.verdict),
            );
        }
        latest
    }

    /// checks 是否处于失败类状态。
    pub fn checks_failed(&self) -> bool {
        self.checks_state
            .is_some_and(|state| state == CheckState::Failure || state.is_failure())
    }
}

/// 通知检测器：保存上一次快照，按差异产出高信号事件（限频、不刷屏）。
#[derive(Debug, Default)]
pub struct NotificationDetector {
    previous: HashMap<u64, PrWatchState>,
}

impl NotificationDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空上一轮快照（例如切换账号/仓库时）。
    pub fn reset(&mut self) {
        self.previous.clear();
    }

    /// 已观测到的 open PR 数量（诊断/测试用）。
    pub fn tracked_count(&self) -> usize {
        self.previous.len()
    }

    /// 比较上一轮与当前 open PR 快照，返回本轮新增的高信号通知事件。
    ///
    /// - `login` 为当前账号（空字符串时所有 reviewer/review 都视为相关）；
    /// - 首次观测到某 PR 时，其当前高信号信号（等待我 review / 已批准 /
    ///   要求修改 / checks 失败）会产生通知；
    /// - 之后只有状态发生变化（新增 reviewer、review 结论变化、checks 从
    ///   非失败变为失败）才产生新事件；
    /// - PR 离开 open 列表后从跟踪集合移除。
    pub fn detect(
        &mut self,
        host: &str,
        repo: &str,
        login: &str,
        current: &[PrWatchState],
    ) -> Vec<NotificationEvent> {
        let login_lc = login.trim().to_ascii_lowercase();
        let mut next = HashMap::new();
        let mut events = Vec::new();
        let mut ordered: Vec<&PrWatchState> = current.iter().filter(|pr| pr.is_open()).collect();
        ordered.sort_by_key(|pr| pr.number);

        for pr in ordered {
            let prev = self.previous.get(&pr.number);
            let author_matches = !login_lc.is_empty()
                && pr
                    .author
                    .as_deref()
                    .is_some_and(|author| author.eq_ignore_ascii_case(&login_lc));
            let requested_me = !login_lc.is_empty()
                && pr
                    .requested_reviewers
                    .iter()
                    .any(|reviewer| reviewer.eq_ignore_ascii_case(&login_lc));

            // 1) review requested：首次观测或本轮新增请求了我。
            if requested_me {
                let was_requested = prev.is_some_and(|prev| {
                    prev.requested_reviewers
                        .iter()
                        .any(|reviewer| reviewer.eq_ignore_ascii_case(&login_lc))
                });
                if !was_requested {
                    let actor = pr.author.clone();
                    events.push(make_event(
                        host,
                        repo,
                        pr,
                        NotificationKind::ReviewRequested,
                        actor.as_deref(),
                        "requested your review",
                        None,
                    ));
                }
            }

            // 2) approved / changes requested：每位 reviewer 的最新结论发生变化。
            let latest = pr.latest_verdicts();
            let i_reviewed = latest.values().any(|(reviewer, _)| {
                !login_lc.is_empty() && reviewer.eq_ignore_ascii_case(&login_lc)
            });
            let relevant_review =
                login_lc.is_empty() || author_matches || requested_me || i_reviewed;
            if relevant_review {
                let previous_latest = prev.map(PrWatchState::latest_verdicts).unwrap_or_default();
                for (key, (reviewer, verdict)) in &latest {
                    let before = previous_latest.get(key).map(|(_, verdict)| *verdict);
                    if before == Some(*verdict) {
                        continue;
                    }
                    let kind = match verdict {
                        ReviewVerdict::Approved => NotificationKind::Approved,
                        ReviewVerdict::ChangesRequested => NotificationKind::ChangesRequested,
                        _ => continue,
                    };
                    let detail = if kind == NotificationKind::Approved {
                        format!("approved by {reviewer}")
                    } else {
                        format!("changes requested by {reviewer}")
                    };
                    let id_key = format!("{reviewer}:{}", pr.head_sha.as_deref().unwrap_or(""));
                    events.push(make_event(
                        host,
                        repo,
                        pr,
                        kind,
                        Some(reviewer),
                        &detail,
                        Some(id_key),
                    ));
                }
            }

            // 3) checks failed：从非失败（或首次观测）变为失败。
            if pr.checks_failed() {
                let relevant_checks = login_lc.is_empty() || author_matches || requested_me;
                let was_failed = prev.is_some_and(PrWatchState::checks_failed);
                if relevant_checks && !was_failed {
                    let detail = format!(
                        "checks failed ({})",
                        pr.checks_state.map(CheckState::as_str).unwrap_or("failure")
                    );
                    let id_key = pr
                        .head_sha
                        .clone()
                        .or_else(|| pr.updated_at.clone())
                        .unwrap_or_default();
                    events.push(make_event(
                        host,
                        repo,
                        pr,
                        NotificationKind::ChecksFailed,
                        None,
                        &detail,
                        Some(id_key),
                    ));
                }
            }

            next.insert(pr.number, pr.clone());
        }

        self.previous = next;
        events.sort_by(|a, b| {
            a.number
                .cmp(&b.number)
                .then_with(|| a.kind.sort_key().cmp(&b.kind.sort_key()))
                .then_with(|| a.id.cmp(&b.id))
        });
        events
    }
}

fn make_event(
    host: &str,
    repo: &str,
    pr: &PrWatchState,
    kind: NotificationKind,
    actor: Option<&str>,
    detail: &str,
    id_key: Option<String>,
) -> NotificationEvent {
    let key = id_key.unwrap_or_default();
    let id = format!("{repo}#{}:{}:{key}", pr.number, kind.as_str());
    NotificationEvent {
        id,
        kind,
        host: host.to_string(),
        repo: repo.to_string(),
        number: pr.number,
        title: pr.title.clone(),
        branch: pr.head_ref.clone(),
        html_url: pr.html_url.clone(),
        actor: actor.map(str::to_string),
        detail: detail.to_string(),
        created_at: pr.updated_at.clone(),
        read: false,
    }
}

// ---------------------------------------------------------------------------
// GraphQL：关注仓库 open PR 状态快照
// ---------------------------------------------------------------------------

const WATCH_PR_QUERY: &str = r#"
query($owner: String!, $name: String!, $first: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: $first, states: [OPEN], orderBy: {field: UPDATED_AT, direction: DESC}, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number
        title
        url
        state
        isDraft
        merged
        updatedAt
        headRefName
        author { login }
        reviewRequests(first: 20) {
          nodes { requestedReviewer { ... on User { login } ... on Team { name slug } } }
        }
        reviews(last: 30) {
          nodes { author { login } state }
        }
        commits(last: 1) {
          nodes { commit { oid statusCheckRollup { state } } }
        }
      }
    }
  }
}
"#;

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchEnvelope {
    repository: Option<GqlWatchRepository>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchRepository {
    #[serde(rename = "pullRequests")]
    pull_requests: Option<GqlWatchConnection>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchConnection {
    #[serde(rename = "pageInfo")]
    page_info: Option<GqlWatchPageInfo>,
    nodes: Vec<GqlWatchPullRequest>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchPullRequest {
    number: u64,
    title: String,
    url: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    merged: bool,
    #[serde(rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(rename = "headRefName")]
    head_ref_name: Option<String>,
    author: Option<GqlWatchLogin>,
    #[serde(rename = "reviewRequests")]
    review_requests: Option<GqlWatchReviewRequests>,
    reviews: Option<GqlWatchReviews>,
    commits: Option<GqlWatchCommits>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchLogin {
    login: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchReviewRequests {
    nodes: Vec<GqlWatchReviewRequestNode>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchReviewRequestNode {
    #[serde(rename = "requestedReviewer")]
    requested_reviewer: Option<GqlWatchReviewer>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchReviewer {
    login: Option<String>,
    name: Option<String>,
    slug: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchReviews {
    nodes: Vec<GqlWatchReview>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchReview {
    author: Option<GqlWatchLogin>,
    state: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchCommits {
    nodes: Vec<GqlWatchCommitNode>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchCommitNode {
    commit: Option<GqlWatchCommit>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchCommit {
    oid: Option<String>,
    #[serde(rename = "statusCheckRollup")]
    status_check_rollup: Option<GqlWatchRollup>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlWatchRollup {
    state: Option<String>,
}

fn map_watch_pull_request(node: GqlWatchPullRequest) -> PrWatchState {
    let mut requested_reviewers = Vec::new();
    if let Some(requests) = node.review_requests {
        for entry in requests.nodes {
            let Some(reviewer) = entry.requested_reviewer else {
                continue;
            };
            let login = reviewer
                .login
                .filter(|login| !login.is_empty())
                .or_else(|| {
                    reviewer
                        .slug
                        .filter(|slug| !slug.is_empty())
                        .or_else(|| reviewer.name.filter(|name| !name.is_empty()))
                });
            if let Some(login) = login {
                requested_reviewers.push(login);
            }
        }
    }
    let reviews = node
        .reviews
        .map(|reviews| {
            reviews
                .nodes
                .into_iter()
                .filter_map(|review| {
                    let reviewer = review.author?.login.filter(|login| !login.is_empty())?;
                    Some(ReviewSignal {
                        reviewer,
                        verdict: ReviewVerdict::parse(&review.state),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut head_sha = None;
    let mut checks_state = None;
    if let Some(commits) = node.commits {
        for entry in commits.nodes {
            let Some(commit) = entry.commit else {
                continue;
            };
            if head_sha.is_none() {
                head_sha = commit.oid.filter(|oid| !oid.is_empty());
            }
            if let Some(rollup) = commit.status_check_rollup
                && let Some(state) = rollup.state
            {
                checks_state = Some(CheckState::parse(&state));
            }
        }
    }
    let merged = node.merged;
    let state = if merged {
        "closed".to_string()
    } else {
        node.state.to_ascii_lowercase()
    };
    PrWatchState {
        number: node.number,
        title: node.title,
        html_url: node.url,
        state,
        draft: node.is_draft,
        merged,
        author: node
            .author
            .and_then(|author| author.login)
            .filter(|login| !login.is_empty()),
        head_ref: node.head_ref_name.filter(|name| !name.is_empty()),
        head_sha,
        requested_reviewers,
        reviews,
        checks_state,
        updated_at: node.updated_at,
    }
}

impl GitHubClient {
    /// 拉取仓库 open PR 的通知轮询快照（GraphQL，一次查询包含 requested
    /// reviewers / reviews / 集合 checks 状态）。
    pub fn get_watched_pull_requests(
        &self,
        owner: &str,
        repo: &str,
    ) -> Result<Vec<PrWatchState>, GitHubError> {
        let mut results = Vec::new();
        let mut after: Option<String> = None;
        for _page in 0..WATCH_PR_MAX_PAGES {
            let variables = serde_json::json!({
                "owner": owner,
                "name": repo,
                "first": WATCH_PR_PAGE_SIZE,
                "after": after,
            });
            let data: GqlWatchEnvelope = self.graphql(WATCH_PR_QUERY, variables)?;
            let connection = data
                .repository
                .and_then(|repo| repo.pull_requests)
                .unwrap_or_default();
            let received = connection.nodes.len();
            for node in connection.nodes {
                results.push(map_watch_pull_request(node));
            }
            let page_info = connection.page_info.unwrap_or_default();
            if !page_info.has_next_page || received == 0 {
                break;
            }
            let Some(cursor) = page_info.end_cursor else {
                break;
            };
            after = Some(cursor);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_pr(number: u64, author: &str, reviewers: &[&str]) -> PrWatchState {
        PrWatchState {
            number,
            title: format!("PR {number}"),
            html_url: format!("https://github.com/o/r/pull/{number}"),
            state: "open".to_string(),
            author: Some(author.to_string()),
            head_ref: Some(format!("feature/{number}")),
            head_sha: Some(format!("sha{number}")),
            requested_reviewers: reviewers.iter().map(|r| r.to_string()).collect(),
            updated_at: Some("2027-01-01T00:00:00Z".to_string()),
            ..PrWatchState::default()
        }
    }

    #[test]
    fn detector_classifies_all_four_signal_kinds() {
        let mut detector = NotificationDetector::new();
        let mut pr = watch_pr(7, "alice", &["me"]);
        pr.reviews = vec![
            ReviewSignal {
                reviewer: "bob".into(),
                verdict: ReviewVerdict::Approved,
            },
            ReviewSignal {
                reviewer: "carol".into(),
                verdict: ReviewVerdict::ChangesRequested,
            },
        ];
        pr.checks_state = Some(CheckState::Failure);
        let events = detector.detect("github.com", "o/r", "me", &[pr]);
        let kinds: Vec<NotificationKind> = events.iter().map(|event| event.kind).collect();
        assert!(kinds.contains(&NotificationKind::ReviewRequested));
        assert!(kinds.contains(&NotificationKind::Approved));
        assert!(kinds.contains(&NotificationKind::ChangesRequested));
        assert!(kinds.contains(&NotificationKind::ChecksFailed));
        assert_eq!(events.len(), 4);
        assert!(
            events
                .iter()
                .all(|event| !event.read && event.repo == "o/r")
        );
        assert!(events.iter().all(|event| event.number == 7));
    }

    #[test]
    fn detector_does_not_repeat_unchanged_signals_and_reports_transitions() {
        let mut detector = NotificationDetector::new();
        let pr = watch_pr(9, "me", &["me"]);
        let first = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&pr));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, NotificationKind::ReviewRequested);

        // 相同快照不重复通知。
        let second = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&pr));
        assert!(second.is_empty(), "{second:?}");

        // bob approve → 新增 approved 通知。
        let mut approved = pr.clone();
        approved.reviews.push(ReviewSignal {
            reviewer: "bob".into(),
            verdict: ReviewVerdict::Approved,
        });
        let third = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&approved));
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].kind, NotificationKind::Approved);
        assert_eq!(third[0].actor.as_deref(), Some("bob"));

        // bob 改为 request changes → changes_requested 通知。
        let mut changed = approved.clone();
        changed.reviews.push(ReviewSignal {
            reviewer: "bob".into(),
            verdict: ReviewVerdict::ChangesRequested,
        });
        let fourth = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&changed));
        assert_eq!(fourth.len(), 1);
        assert_eq!(fourth[0].kind, NotificationKind::ChangesRequested);

        // checks failed → 一次通知；之后恢复成功再失败 → 再通知。
        let mut failing = changed.clone();
        failing.checks_state = Some(CheckState::Failure);
        let fifth = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&failing));
        assert_eq!(fifth.len(), 1);
        assert_eq!(fifth[0].kind, NotificationKind::ChecksFailed);
        assert!(
            detector
                .detect("github.com", "o/r", "me", std::slice::from_ref(&failing))
                .is_empty()
        );
        let mut recovered = failing.clone();
        recovered.checks_state = Some(CheckState::Success);
        assert!(
            detector
                .detect("github.com", "o/r", "me", &[recovered])
                .is_empty()
        );
        let sixth = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&failing));
        assert_eq!(sixth.len(), 1);
        assert_eq!(sixth[0].kind, NotificationKind::ChecksFailed);

        // PR 合并/关闭后不再通知且从跟踪集合移除。
        let mut merged = failing;
        merged.merged = true;
        merged.state = "closed".into();
        assert!(
            detector
                .detect("github.com", "o/r", "me", &[merged])
                .is_empty()
        );
        assert_eq!(detector.tracked_count(), 0);
    }

    #[test]
    fn detector_filters_by_login_relevance() {
        let mut detector = NotificationDetector::new();
        // 别人 PR，请求别人 review，checks 失败：与 login 无关 → 不通知。
        let mut pr = watch_pr(11, "alice", &["bob"]);
        pr.checks_state = Some(CheckState::Failure);
        pr.reviews = vec![ReviewSignal {
            reviewer: "bob".into(),
            verdict: ReviewVerdict::Approved,
        }];
        let events = detector.detect("github.com", "o/r", "me", std::slice::from_ref(&pr));
        assert!(events.is_empty(), "{events:?}");

        // 我的 PR：approved / changes requested / checks failed 都应通知。
        let mine = watch_pr(12, "me", &[]);
        let mut mine = mine;
        mine.reviews = vec![ReviewSignal {
            reviewer: "bob".into(),
            verdict: ReviewVerdict::Approved,
        }];
        let events = detector.detect("github.com", "o/r", "me", &[pr, mine]);
        assert!(events.iter().all(|event| event.number == 12));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, NotificationKind::Approved);
    }

    #[test]
    fn review_verdict_parse_maps_graphql_states() {
        assert_eq!(ReviewVerdict::parse("APPROVED"), ReviewVerdict::Approved);
        assert_eq!(
            ReviewVerdict::parse("changes_requested"),
            ReviewVerdict::ChangesRequested
        );
        assert_eq!(ReviewVerdict::parse("COMMENTED"), ReviewVerdict::Commented);
        assert_eq!(ReviewVerdict::parse("DISMISSED"), ReviewVerdict::Dismissed);
        assert_eq!(ReviewVerdict::parse("PENDING"), ReviewVerdict::Pending);
    }

    #[test]
    fn event_id_and_summary_are_stable() {
        let mut detector = NotificationDetector::new();
        let pr = watch_pr(5, "alice", &["me"]);
        let events = detector.detect("github.com", "o/r", "me", &[pr]);
        assert_eq!(events[0].id, "o/r#5:review_requested:");
        assert!(events[0].summary().contains("请求 Review"));
        assert!(events[0].summary().contains("o/r#5"));
    }
}
