//! 分支清理合并检测（issue #68 / docs/plan.md §10.14 P3）。
//!
//! # 已合并判定（覆盖 squash / rebase merge）
//! 传统 `git branch --merged` 只能发现 fast-forward / merge commit 的已合并
//! 分支；squash merge 与 rebase merge 会在 base 上生成新提交，原分支的提交
//! SHA 不在 base 历史中，仍会被判定为「未合并」。本模块按「PR 语义」匹配：
//! - 已合并 PR（`merged == true` / `merged_at` 非空）的 `head.ref` 与本地分支
//!   同名，且 PR head repo 属于当前本地仓库的 GitHub remote 集合 → 视为已合并；
//! - 同时保留本地判定（`LocalBranchInfo::merged_into_base`，来自
//!   `git branch --merged <base>`）用于没有 PR 的本地分支；
//! - 删除参数由 [`delete_branch_args`] 生成（PR 已合并的 squash/rebase 场景
//!   用 `-D`，本地已并入 base 且无 PR 用 `-d`），**只生成参数，绝不自动删除**，
//!   必须由 UI 显式确认后执行。

use crate::models::PullRequest;

/// 默认受保护分支（不允许清理）。
pub const DEFAULT_PROTECTED_BRANCHES: [&str; 2] = ["main", "master"];

/// 本地分支信息（由 UI 侧通过 git 子进程采集）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalBranchInfo {
    pub name: String,
    pub sha: String,
    pub is_current: bool,
    /// 分支 tip 可从 base 分支到达（`git branch --merged <base>`）。
    pub merged_into_base: bool,
    pub upstream: Option<String>,
    pub last_commit_time: Option<i64>,
}

/// 清理建议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanupSuggestion {
    /// 当前分支：不建议删除。
    Current,
    /// 受保护分支（main/master 等）：禁止删除。
    Protected,
    /// 已合并 PR（含 squash/rebase merge）：建议清理（`git branch -D`）。
    DeleteMergedPr,
    /// 本地已并入 base（无 PR）：建议清理（`git branch -d`）。
    DeleteLocalMerged,
    /// 有关联 open/closed 未合并 PR，或未合并：保留。
    Keep,
}

impl CleanupSuggestion {
    pub fn label(self) -> &'static str {
        match self {
            Self::Current => "当前分支",
            Self::Protected => "受保护",
            Self::DeleteMergedPr => "建议清理（PR 已合并）",
            Self::DeleteLocalMerged => "建议清理（已并入 base）",
            Self::Keep => "保留",
        }
    }

    /// 是否建议清理（非当前 / 非受保护 / PR 已合并或本地已并入）。
    pub fn suggests_cleanup(self) -> bool {
        matches!(self, Self::DeleteMergedPr | Self::DeleteLocalMerged)
    }
}

/// 分支清理视图的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCleanupItem {
    pub branch: String,
    pub sha: String,
    pub is_current: bool,
    /// 是否已合并（已合并 PR 或本地已并入 base）。
    pub merged: bool,
    /// 匹配到的已合并 PR。
    pub merged_pr: Option<PullRequest>,
    /// 匹配到的 open PR（未合并时展示关联）。
    pub open_pr: Option<PullRequest>,
    /// 匹配到的 closed 未合并 PR。
    pub closed_pr: Option<PullRequest>,
    pub suggestion: CleanupSuggestion,
    pub reason: String,
    /// 是否本地已并入 base（决定 `-d` vs `-D` 的依据之一）。
    pub merged_into_base: bool,
    pub is_protected: bool,
}

impl BranchCleanupItem {
    /// 关联 PR 编号（优先已合并 PR，其次 open / closed）。
    pub fn pr_number(&self) -> Option<u64> {
        self.merged_pr
            .as_ref()
            .or(self.open_pr.as_ref())
            .or(self.closed_pr.as_ref())
            .map(|pr| pr.number)
    }

    /// 关联 PR 展示文案（无关联 PR 时为 `无 PR`）。
    pub fn pr_label(&self) -> String {
        if let Some(pr) = &self.merged_pr {
            format!("#{} merged", pr.number)
        } else if let Some(pr) = &self.open_pr {
            format!("#{} open", pr.number)
        } else if let Some(pr) = &self.closed_pr {
            format!("#{} closed", pr.number)
        } else {
            "无 PR".to_string()
        }
    }
}

fn branch_ref_repo(branch: &crate::models::BranchRef) -> Option<&str> {
    branch
        .repo
        .as_ref()
        .map(|repo| repo.full_name.as_str())
        .filter(|name| !name.is_empty())
}

/// PR 是否关联到本地分支：`head.ref == branch` 且 head repo 属于当前本地仓库
/// 的 GitHub remote 集合；head repo 已删除时回退按 `head.label` 的 owner 匹配。
/// （与 ui-workbench 的 `match_pr_to_branch` 同语义，保留在 github crate 供
/// 纯函数测试与跨调用复用。）
pub fn pr_matches_branch(pr: &PullRequest, branch: &str, local_full_names: &[String]) -> bool {
    let Some(head) = pr.head.as_ref() else {
        return false;
    };
    if head.ref_name != branch {
        return false;
    }
    if let Some(repo_name) = branch_ref_repo(head) {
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

fn is_protected_name(branch: &str, protected: &[&str]) -> bool {
    DEFAULT_PROTECTED_BRANCHES
        .iter()
        .chain(protected.iter())
        .any(|name| name.eq_ignore_ascii_case(branch))
}

fn pick_prs<'a>(
    branch: &str,
    prs: &'a [PullRequest],
    local_full_names: &[String],
) -> (
    Option<&'a PullRequest>,
    Option<&'a PullRequest>,
    Option<&'a PullRequest>,
) {
    let mut merged: Option<&PullRequest> = None;
    let mut open: Option<&PullRequest> = None;
    let mut closed: Option<&PullRequest> = None;
    for pr in prs {
        if !pr_matches_branch(pr, branch, local_full_names) {
            continue;
        }
        if pr.is_merged() {
            let replace = merged.is_none_or(|existing| pr.number > existing.number);
            if replace {
                merged = Some(pr);
            }
        } else if pr.state.eq_ignore_ascii_case("open") {
            let replace = open.is_none_or(|existing| pr.number > existing.number);
            if replace {
                open = Some(pr);
            }
        } else {
            let replace = closed.is_none_or(|existing| pr.number > existing.number);
            if replace {
                closed = Some(pr);
            }
        }
    }
    (merged, open, closed)
}

/// 根据本地分支与仓库 PR 列表生成分支清理视图（保持本地分支顺序）。
pub fn build_branch_cleanup(
    branches: &[LocalBranchInfo],
    prs: &[PullRequest],
    local_full_names: &[String],
    protected: &[&str],
) -> Vec<BranchCleanupItem> {
    branches
        .iter()
        .map(|branch| {
            let (merged_pr, open_pr, closed_pr) =
                pick_prs(&branch.name, prs, local_full_names);
            let is_protected = is_protected_name(&branch.name, protected);
            let merged = merged_pr.is_some() || branch.merged_into_base;
            let (suggestion, reason) = if branch.is_current {
                (CleanupSuggestion::Current, "当前所在分支（不删除）".to_string())
            } else if is_protected {
                (CleanupSuggestion::Protected, "受保护分支（禁止删除）".to_string())
            } else if let Some(pr) = merged_pr {
                (
                    CleanupSuggestion::DeleteMergedPr,
                    format!(
                        "PR #{} 已合并（含 squash/rebase merge：按 PR head 分支匹配；删除用 git branch -D 并需显式确认）",
                        pr.number
                    ),
                )
            } else if branch.merged_into_base {
                (
                    CleanupSuggestion::DeleteLocalMerged,
                    "分支 tip 已可从 base 到达（git branch -d）".to_string(),
                )
            } else if let Some(pr) = open_pr {
                (
                    CleanupSuggestion::Keep,
                    format!("关联 open PR #{}，保留", pr.number),
                )
            } else if let Some(pr) = closed_pr {
                (
                    CleanupSuggestion::Keep,
                    format!("关联已关闭未合并 PR #{}，保留", pr.number),
                )
            } else {
                (CleanupSuggestion::Keep, "未发现已合并 PR，且未并入 base".to_string())
            };
            BranchCleanupItem {
                branch: branch.name.clone(),
                sha: branch.sha.clone(),
                is_current: branch.is_current,
                merged,
                merged_pr: merged_pr.cloned(),
                open_pr: open_pr.cloned(),
                closed_pr: closed_pr.cloned(),
                suggestion,
                reason,
                merged_into_base: branch.merged_into_base,
                is_protected,
            }
        })
        .collect()
}

/// 本地删除分支的 git 参数（不含 `git` 可执行文件本身）：
/// - 当前分支 / 受保护分支返回 `None`（禁止删除）；
/// - PR 已合并（squash/rebase 可能不在 base 历史）或本地未并入 → `-D`；
/// - 本地已并入 base 且无 PR 依赖 → `-d`。
///
/// 调用方必须显式确认后才执行；本函数不执行任何命令。
pub fn delete_branch_args(item: &BranchCleanupItem) -> Option<Vec<String>> {
    if item.is_current
        || item.is_protected
        || matches!(
            item.suggestion,
            CleanupSuggestion::Current | CleanupSuggestion::Protected
        )
    {
        return None;
    }
    validate_branch_name(&item.branch).ok()?;
    let safe_local = item.merged_into_base && item.merged_pr.is_none();
    Some(vec![
        "branch".to_string(),
        if safe_local { "-d" } else { "-D" }.to_string(),
        "--".to_string(),
        item.branch.clone(),
    ])
}

/// 校验待删除分支名（防止参数注入 / 非法 refname）。
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("分支名不能为空".to_string());
    }
    if name != name.trim() {
        return Err("分支名不能包含首尾空白".to_string());
    }
    if name == "HEAD" || name == "@" {
        return Err("不能删除 HEAD".to_string());
    }
    if name.starts_with('-') {
        return Err("分支名不能以 - 开头".to_string());
    }
    if name.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err("分支名不能包含空白/控制字符".to_string());
    }
    if name.contains("..")
        || name.contains("@{")
        || name
            .chars()
            .any(|ch| matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.ends_with('/')
        || name.starts_with('/')
    {
        return Err(format!("非法分支名：{name}"));
    }
    Ok(())
}

/// 校验并返回待删除分支参数（当前分支 / 受保护分支 / 非法名直接报错）。
pub fn confirm_branch_delete_args(
    item: &BranchCleanupItem,
    protected: &[&str],
) -> Result<Vec<String>, String> {
    validate_branch_name(&item.branch)?;
    if item.is_current {
        return Err("不能删除当前分支".to_string());
    }
    if item.is_protected || is_protected_name(&item.branch, protected) {
        return Err(format!("受保护分支不能删除：{}", item.branch));
    }
    delete_branch_args(item).ok_or_else(|| format!("该分支不可删除：{}", item.branch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{BranchRef, RepositoryRef, User};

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
            html_url: None,
            clone_url: None,
            ssh_url: None,
            fork,
        }
    }

    fn pr(
        number: u64,
        state: &str,
        merged: bool,
        head_ref: &str,
        head_repo: Option<&str>,
    ) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR {number}"),
            state: state.to_string(),
            merged,
            merged_at: if merged {
                Some("2027-01-01T00:00:00Z".to_string())
            } else {
                None
            },
            head: Some(BranchRef {
                ref_name: head_ref.to_string(),
                sha: format!("sha{number}"),
                label: Some(format!("o:{head_ref}")),
                repo: head_repo.map(|name| repo_ref(name, false)),
            }),
            html_url: format!("https://github.com/o/r/pull/{number}"),
            updated_at: Some("2027-01-01T00:00:00Z".to_string()),
            ..PullRequest::default()
        }
    }

    fn branch(name: &str, current: bool, merged_into_base: bool) -> LocalBranchInfo {
        LocalBranchInfo {
            name: name.to_string(),
            sha: format!("sha-{name}"),
            is_current: current,
            merged_into_base,
            upstream: None,
            last_commit_time: None,
        }
    }

    #[test]
    fn squash_and_rebase_merged_prs_match_local_branches() {
        let local = vec!["o/r".to_string()];
        let prs = vec![
            pr(10, "closed", true, "feature/squash", Some("o/r")),
            pr(11, "closed", true, "feature/rebase", Some("o/r")),
            pr(12, "closed", true, "feature/merge", Some("o/r")),
        ];
        let branches = vec![
            branch("feature/squash", false, false),
            branch("feature/rebase", false, false),
            branch("feature/merge", false, false),
        ];
        let items = build_branch_cleanup(&branches, &prs, &local, &[]);
        assert_eq!(items.len(), 3);
        for (item, expected_pr) in items.iter().zip([10u64, 11, 12]) {
            assert!(item.merged, "{} should be merged via PR", item.branch);
            assert_eq!(item.suggestion, CleanupSuggestion::DeleteMergedPr);
            assert_eq!(
                item.merged_pr.as_ref().map(|pr| pr.number),
                Some(expected_pr)
            );
            // squash/rebase 提交不在 base 历史中 → 使用 -D（需显式确认）。
            let args = delete_branch_args(item).expect("delete args");
            assert_eq!(
                args,
                vec![
                    "branch".to_string(),
                    "-D".to_string(),
                    "--".to_string(),
                    item.branch.clone()
                ]
            );
        }
    }

    #[test]
    fn fork_pr_does_not_match_local_branch() {
        let local = vec!["o/r".to_string()];
        // head repo 是 fork（other/r），不属于本地 remote 集合 → 不匹配。
        let prs = vec![pr(20, "closed", true, "feature/x", Some("other/r"))];
        let branches = vec![branch("feature/x", false, false)];
        let items = build_branch_cleanup(&branches, &prs, &local, &[]);
        assert!(!items[0].merged);
        assert_eq!(items[0].suggestion, CleanupSuggestion::Keep);
        assert!(items[0].merged_pr.is_none());
    }

    #[test]
    fn closed_unmerged_pr_is_kept_and_open_pr_is_reported() {
        let local = vec!["o/r".to_string()];
        let prs = vec![
            pr(30, "closed", false, "feature/closed", Some("o/r")),
            pr(31, "open", false, "feature/open", Some("o/r")),
        ];
        let branches = vec![
            branch("feature/closed", false, false),
            branch("feature/open", false, false),
        ];
        let items = build_branch_cleanup(&branches, &prs, &local, &[]);
        assert!(!items[0].merged);
        assert_eq!(items[0].suggestion, CleanupSuggestion::Keep);
        assert_eq!(items[0].pr_label(), "#30 closed");
        assert_eq!(items[0].open_pr, None);
        assert!(!items[1].merged);
        assert_eq!(items[1].suggestion, CleanupSuggestion::Keep);
        assert_eq!(items[1].pr_label(), "#31 open");
        assert!(items[1].pr_number() == Some(31));
    }

    #[test]
    fn local_merged_branch_without_pr_uses_safe_delete() {
        let branches = vec![
            branch("feature/local", false, true),
            branch("feature/unmerged", false, false),
        ];
        let items = build_branch_cleanup(&branches, &[], &["o/r".to_string()], &[]);
        assert_eq!(items[0].suggestion, CleanupSuggestion::DeleteLocalMerged);
        assert!(items[0].merged);
        let args = delete_branch_args(&items[0]).unwrap();
        assert_eq!(
            args,
            vec![
                "branch".to_string(),
                "-d".to_string(),
                "--".to_string(),
                "feature/local".to_string()
            ]
        );
        assert_eq!(items[1].suggestion, CleanupSuggestion::Keep);
        assert!(
            delete_branch_args(&items[1]).is_some(),
            "未合并分支仍可显式确认强制删除"
        );
        assert_eq!(
            delete_branch_args(&items[1]).unwrap(),
            vec![
                "branch".to_string(),
                "-D".to_string(),
                "--".to_string(),
                "feature/unmerged".to_string()
            ]
        );
    }

    #[test]
    fn current_and_protected_branches_cannot_be_deleted() {
        let branches = vec![
            branch("main", false, true),
            branch("master", false, true),
            branch("feature/current", true, true),
        ];
        let items = build_branch_cleanup(&branches, &[], &["o/r".to_string()], &[]);
        assert_eq!(items[0].suggestion, CleanupSuggestion::Protected);
        assert_eq!(items[1].suggestion, CleanupSuggestion::Protected);
        assert_eq!(items[2].suggestion, CleanupSuggestion::Current);
        assert!(delete_branch_args(&items[0]).is_none());
        assert!(delete_branch_args(&items[1]).is_none());
        assert!(delete_branch_args(&items[2]).is_none());
        assert!(confirm_branch_delete_args(&items[0], &[]).is_err());
        assert!(confirm_branch_delete_args(&items[2], &[]).is_err());
    }

    #[test]
    fn branch_name_validation_rejects_injection_and_bad_refs() {
        for bad in [
            "",
            "  ",
            "-D",
            "HEAD",
            "feature x",
            "a..b",
            "a~1",
            "a^2",
            "a:b",
            "a?",
            "a*",
            "a[0]",
            "a\\b",
            "a.lock",
            "a/",
        ] {
            assert!(validate_branch_name(bad).is_err(), "should reject {bad:?}");
        }
        assert!(validate_branch_name("feature/x-1_2").is_ok());
        assert!(validate_branch_name("pr-42").is_ok());
    }
}
