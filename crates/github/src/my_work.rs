//! My Work 跨仓库收件箱（issue #68 / docs/plan.md §10.14 P3）。
//!
//! # 范围
//! - 一次 GraphQL 查询（3 个 `search` 别名）拉取：
//!   - 我的 open PR（`is:pr is:open author:@me`）；
//!   - 待我 review 的 open PR（`is:pr is:open review-requested:@me`）；
//!   - assigned 给我的 open PR（`is:pr is:open assignee:@me`）；
//! - 同一 PR 出现在多个类别时合并为一条（保留全部类别标记）；
//! - 客户端过滤 [`MyWorkFilter`]（All / Authored / ReviewRequested / Assigned）。
//!
//! 与仓库 PR 面板（`PrHub`）不同，My Work 是跨仓库视图：每个条目携带
//! `repo`（`owner/repo`）与 `html_url`，点击时由 UI 匹配已打开的仓库标签。

use serde::{Deserialize, Serialize};

use crate::client::GitHubClient;
use crate::error::GitHubError;
use crate::models::CheckState;

/// 每个 search 别名最多拉取的条目数（GraphQL `first`）。
pub const MY_WORK_PAGE_SIZE: usize = 50;

/// My Work 类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MyWorkCategory {
    /// 我创建的 PR。
    Authored,
    /// 待我 review 的 PR。
    ReviewRequested,
    /// assigned 给我的 PR。
    Assigned,
}

impl MyWorkCategory {
    pub const ALL: [MyWorkCategory; 3] = [Self::Authored, Self::ReviewRequested, Self::Assigned];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authored => "authored",
            Self::ReviewRequested => "review_requested",
            Self::Assigned => "assigned",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Authored => "我的 PR",
            Self::ReviewRequested => "待我 Review",
            Self::Assigned => "Assigned",
        }
    }

    /// 对应 GraphQL search 查询串。
    pub fn search_query(self) -> &'static str {
        match self {
            Self::Authored => "is:pr is:open author:@me",
            Self::ReviewRequested => "is:pr is:open review-requested:@me",
            Self::Assigned => "is:pr is:open assignee:@me",
        }
    }
}

/// My Work 收件箱筛选器。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MyWorkFilter {
    #[default]
    All,
    Authored,
    ReviewRequested,
    Assigned,
}

impl MyWorkFilter {
    pub const ALL: [MyWorkFilter; 4] = [
        Self::All,
        Self::Authored,
        Self::ReviewRequested,
        Self::Assigned,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Authored => "authored",
            Self::ReviewRequested => "review_requested",
            Self::Assigned => "assigned",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Authored => "我的 PR",
            Self::ReviewRequested => "待我 Review",
            Self::Assigned => "Assigned",
        }
    }

    /// 条目是否命中该筛选器。
    pub fn matches(self, item: &MyWorkItem) -> bool {
        match self {
            Self::All => true,
            Self::Authored => item.in_category(MyWorkCategory::Authored),
            Self::ReviewRequested => item.in_category(MyWorkCategory::ReviewRequested),
            Self::Assigned => item.in_category(MyWorkCategory::Assigned),
        }
    }
}

/// My Work 收件箱条目（跨仓库 PR）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MyWorkItem {
    /// `owner/repo`。
    pub repo: String,
    pub number: u64,
    pub title: String,
    /// `open` / `closed` / `merged`（小写）。
    pub state: String,
    pub draft: bool,
    pub merged: bool,
    pub author: Option<String>,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub html_url: String,
    pub updated_at: Option<String>,
    pub review_decision: Option<String>,
    pub checks_state: Option<CheckState>,
    /// 命中的类别（可能多个）。
    pub categories: Vec<MyWorkCategory>,
}

impl MyWorkItem {
    pub fn in_category(&self, category: MyWorkCategory) -> bool {
        self.categories.contains(&category)
    }

    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open") && !self.merged
    }

    /// 展示状态（`Open` / `Draft` / `Merged` / `Closed`）。
    pub fn display_state(&self) -> &'static str {
        if self.merged || self.state.eq_ignore_ascii_case("merged") {
            "Merged"
        } else if self.state.eq_ignore_ascii_case("open") {
            if self.draft { "Draft" } else { "Open" }
        } else {
            "Closed"
        }
    }

    /// 类别标签（`我的 PR / 待我 Review / Assigned` 以 ` · ` 连接）。
    pub fn category_labels(&self) -> String {
        self.categories
            .iter()
            .map(|category| category.label())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// 按筛选器过滤 My Work 条目（保持原有顺序）。
pub fn filter_my_work(items: &[MyWorkItem], filter: MyWorkFilter) -> Vec<MyWorkItem> {
    items
        .iter()
        .filter(|item| filter.matches(item))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// GraphQL 查询
// ---------------------------------------------------------------------------

/// 一次拉取三类 My Work 条目的 GraphQL 查询。
pub const MY_WORK_QUERY: &str = r#"
query($authored: String!, $reviewRequested: String!, $assigned: String!, $first: Int!) {
  authored: search(query: $authored, type: ISSUE, first: $first) {
    nodes { ... on PullRequest { ...MyWorkPr } }
  }
  reviewRequested: search(query: $reviewRequested, type: ISSUE, first: $first) {
    nodes { ... on PullRequest { ...MyWorkPr } }
  }
  assigned: search(query: $assigned, type: ISSUE, first: $first) {
    nodes { ... on PullRequest { ...MyWorkPr } }
  }
}

fragment MyWorkPr on PullRequest {
  number
  title
  state
  isDraft
  merged
  url
  updatedAt
  headRefName
  baseRefName
  reviewDecision
  author { login }
  repository { nameWithOwner url }
  commits(last: 1) {
    nodes { commit { statusCheckRollup { state } } }
  }
}
"#;

/// 构造 My Work GraphQL 变量（三项搜索查询 + first）。
pub fn my_work_variables() -> serde_json::Value {
    serde_json::json!({
        "authored": MyWorkCategory::Authored.search_query(),
        "reviewRequested": MyWorkCategory::ReviewRequested.search_query(),
        "assigned": MyWorkCategory::Assigned.search_query(),
        "first": MY_WORK_PAGE_SIZE,
    })
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkEnvelope {
    authored: Option<GqlMyWorkSearch>,
    #[serde(rename = "reviewRequested")]
    review_requested: Option<GqlMyWorkSearch>,
    assigned: Option<GqlMyWorkSearch>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkSearch {
    nodes: Vec<GqlMyWorkNode>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkNode {
    number: u64,
    title: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    merged: bool,
    url: String,
    #[serde(rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(rename = "headRefName")]
    head_ref_name: Option<String>,
    #[serde(rename = "baseRefName")]
    base_ref_name: Option<String>,
    #[serde(rename = "reviewDecision")]
    review_decision: Option<String>,
    author: Option<GqlMyWorkAuthor>,
    repository: Option<GqlMyWorkRepo>,
    commits: Option<GqlMyWorkCommits>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkAuthor {
    login: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkRepo {
    #[serde(rename = "nameWithOwner")]
    name_with_owner: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkCommits {
    nodes: Vec<GqlMyWorkCommitNode>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkCommitNode {
    commit: Option<GqlMyWorkCommit>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkCommit {
    #[serde(rename = "statusCheckRollup")]
    status_check_rollup: Option<GqlMyWorkRollup>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct GqlMyWorkRollup {
    state: Option<String>,
}

fn map_my_work_item(node: GqlMyWorkNode, category: MyWorkCategory) -> Option<MyWorkItem> {
    if node.number == 0 {
        return None;
    }
    let repo = node
        .repository
        .and_then(|repo| repo.name_with_owner)
        .filter(|name| !name.is_empty())?;
    let mut checks_state = None;
    if let Some(commits) = node.commits {
        for entry in commits.nodes {
            if let Some(commit) = entry.commit
                && let Some(rollup) = commit.status_check_rollup
                && let Some(state) = rollup.state
            {
                checks_state = Some(CheckState::parse(&state));
                break;
            }
        }
    }
    let merged = node.merged || node.state.eq_ignore_ascii_case("merged");
    let state = if merged {
        "merged".to_string()
    } else {
        node.state.to_ascii_lowercase()
    };
    Some(MyWorkItem {
        repo,
        number: node.number,
        title: node.title,
        state,
        draft: node.is_draft,
        merged,
        author: node.author.and_then(|author| author.login),
        head_ref: node.head_ref_name.filter(|name| !name.is_empty()),
        base_ref: node.base_ref_name.filter(|name| !name.is_empty()),
        html_url: node.url,
        updated_at: node.updated_at,
        review_decision: node.review_decision,
        checks_state,
        categories: vec![category],
    })
}

fn merge_my_work(entries: Vec<(MyWorkCategory, MyWorkItem)>) -> Vec<MyWorkItem> {
    let mut merged: Vec<MyWorkItem> = Vec::new();
    for (category, item) in entries {
        let key = item.repo.to_ascii_lowercase();
        if let Some(existing) = merged.iter_mut().find(|existing| {
            existing.number == item.number && existing.repo.to_ascii_lowercase() == key
        }) {
            if !existing.categories.contains(&category) {
                existing.categories.push(category);
            }
            continue;
        }
        merged.push(item);
    }
    merged.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| {
                a.repo
                    .to_ascii_lowercase()
                    .cmp(&b.repo.to_ascii_lowercase())
            })
            .then_with(|| a.number.cmp(&b.number))
    });
    merged
}

impl GitHubClient {
    /// 跨仓库 My Work 收件箱（单次 GraphQL 查询：我的 PR / 待我 review /
    /// assigned）。同一 PR 多类别命中时合并为一条。
    pub fn get_my_work(&self) -> Result<Vec<MyWorkItem>, GitHubError> {
        let data: GqlMyWorkEnvelope = self.graphql(MY_WORK_QUERY, my_work_variables())?;
        let mut entries: Vec<(MyWorkCategory, MyWorkItem)> = Vec::new();
        let groups: [(Option<GqlMyWorkSearch>, MyWorkCategory); 3] = [
            (data.authored, MyWorkCategory::Authored),
            (data.review_requested, MyWorkCategory::ReviewRequested),
            (data.assigned, MyWorkCategory::Assigned),
        ];
        for (search, category) in groups {
            for node in search.unwrap_or_default().nodes {
                if let Some(item) = map_my_work_item(node, category) {
                    entries.push((category, item));
                }
            }
        }
        Ok(merge_my_work(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(repo: &str, number: u64, categories: &[MyWorkCategory]) -> MyWorkItem {
        MyWorkItem {
            repo: repo.to_string(),
            number,
            title: format!("PR {number}"),
            state: "open".into(),
            html_url: format!("https://github.com/{repo}/pull/{number}"),
            updated_at: Some("2027-01-01T00:00:00Z".into()),
            categories: categories.to_vec(),
            ..MyWorkItem::default()
        }
    }

    #[test]
    fn filter_matches_categories() {
        let items = vec![
            item("o/a", 1, &[MyWorkCategory::Authored]),
            item(
                "o/b",
                2,
                &[MyWorkCategory::Authored, MyWorkCategory::ReviewRequested],
            ),
            item("o/c", 3, &[MyWorkCategory::Assigned]),
        ];
        assert_eq!(filter_my_work(&items, MyWorkFilter::All).len(), 3);
        assert_eq!(
            filter_my_work(&items, MyWorkFilter::Authored)
                .iter()
                .map(|item| item.number)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            filter_my_work(&items, MyWorkFilter::ReviewRequested)
                .iter()
                .map(|item| item.number)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(
            filter_my_work(&items, MyWorkFilter::Assigned)
                .iter()
                .map(|item| item.number)
                .collect::<Vec<_>>(),
            vec![3]
        );
    }

    #[test]
    fn merge_dedupes_same_pr_across_categories_and_sorts_by_updated_at() {
        let mut a = item("o/a", 1, &[MyWorkCategory::Authored]);
        a.updated_at = Some("2027-01-02T00:00:00Z".into());
        let mut a_dup = item("O/A", 1, &[MyWorkCategory::Assigned]);
        a_dup.updated_at = Some("2027-01-01T00:00:00Z".into());
        let mut b = item("o/b", 2, &[MyWorkCategory::ReviewRequested]);
        b.updated_at = Some("2027-01-03T00:00:00Z".into());
        let merged = merge_my_work(vec![
            (MyWorkCategory::Authored, a),
            (MyWorkCategory::Assigned, a_dup),
            (MyWorkCategory::ReviewRequested, b),
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].number, 2);
        assert_eq!(merged[1].number, 1);
        assert_eq!(
            merged[1].categories,
            vec![MyWorkCategory::Authored, MyWorkCategory::Assigned]
        );
        assert_eq!(merged[1].category_labels(), "我的 PR · Assigned");
    }

    #[test]
    fn display_state_covers_open_draft_merged_closed() {
        let mut entry = item("o/a", 1, &[MyWorkCategory::Authored]);
        assert_eq!(entry.display_state(), "Open");
        entry.draft = true;
        assert_eq!(entry.display_state(), "Draft");
        entry.merged = true;
        assert_eq!(entry.display_state(), "Merged");
        entry.merged = false;
        entry.state = "closed".into();
        assert_eq!(entry.display_state(), "Closed");
    }

    #[test]
    fn variables_contain_three_search_queries() {
        let vars = my_work_variables();
        assert_eq!(vars["authored"], "is:pr is:open author:@me");
        assert_eq!(
            vars["reviewRequested"],
            "is:pr is:open review-requested:@me"
        );
        assert_eq!(vars["assigned"], "is:pr is:open assignee:@me");
        assert_eq!(vars["first"], MY_WORK_PAGE_SIZE);
        assert!(MY_WORK_QUERY.contains("authored: search"));
        assert!(MY_WORK_QUERY.contains("reviewRequested: search"));
        assert!(MY_WORK_QUERY.contains("assigned: search"));
    }
}
