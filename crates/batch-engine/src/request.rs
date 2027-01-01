//! 批量请求模型：每项任务 = 仓库 × 操作 × 预检策略（逐仓库可改选）。
//!
//! 选择集就是 `tasks` 列表本身：引擎只解析/预检/执行列表里的仓库，绝不
//! 根据 RepoGroup 或扫描报告隐式扩展未选中的仓库。

use std::path::{Path, PathBuf};

use workspace_scan::{DiscoveredRepo, RepoGroup, ScanReport};

use crate::layout::normalize_path_key;
use crate::operation::Operation;
use crate::precheck::{DirtyPolicy, RepoPolicy};

/// 单条批量任务（仓库 × 操作 × 预检策略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTask {
    /// 仓库路径（工作区或 bare）。
    pub repo: PathBuf,
    /// 对该仓库执行的操作。
    pub operation: Operation,
    /// 该仓库的预检策略（默认全部跳过；可逐仓改选）。
    pub policy: RepoPolicy,
}

impl BatchTask {
    /// 默认策略的任务。
    pub fn new(repo: impl Into<PathBuf>, operation: Operation) -> Self {
        Self {
            repo: repo.into(),
            operation,
            policy: RepoPolicy::default(),
        }
    }

    /// 替换本任务策略。
    pub fn with_policy(mut self, policy: RepoPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// 替换本任务脏工作区策略。
    pub fn with_dirty_policy(mut self, dirty: DirtyPolicy) -> Self {
        self.policy.dirty = dirty;
        self
    }
}

/// 一次批量运行的选择集与逐仓配置。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BatchRequest {
    /// 选中任务列表（顺序即报告行顺序）。
    pub tasks: Vec<BatchTask>,
}

impl BatchRequest {
    /// 对一组仓库应用同一操作（策略取默认全部跳过）。
    pub fn new<I, P>(operation: Operation, repos: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        Self {
            tasks: repos
                .into_iter()
                .map(|repo| BatchTask::new(repo, operation.clone()))
                .collect(),
        }
    }

    /// 由显式任务列表构造（支持逐仓不同操作/策略）。
    pub fn from_tasks(tasks: Vec<BatchTask>) -> Self {
        Self { tasks }
    }

    /// 单个任务。
    pub fn single(repo: impl Into<PathBuf>, operation: Operation, policy: RepoPolicy) -> Self {
        Self {
            tasks: vec![BatchTask {
                repo: repo.into(),
                operation,
                policy,
            }],
        }
    }

    /// 追加一个任务。
    pub fn with_task(
        mut self,
        repo: impl Into<PathBuf>,
        operation: Operation,
        policy: RepoPolicy,
    ) -> Self {
        self.tasks.push(BatchTask {
            repo: repo.into(),
            operation,
            policy,
        });
        self
    }

    /// 为指定仓库（匹配所有该仓库任务）替换预检策略。
    pub fn with_policy(mut self, repo: impl AsRef<Path>, policy: RepoPolicy) -> Self {
        let key = normalize_path_key(repo.as_ref());
        for task in &mut self.tasks {
            if normalize_path_key(&task.repo) == key {
                task.policy = policy;
            }
        }
        self
    }

    /// 为指定仓库替换脏工作区策略（保留其他策略）。
    pub fn with_dirty_policy(mut self, repo: impl AsRef<Path>, dirty: DirtyPolicy) -> Self {
        let key = normalize_path_key(repo.as_ref());
        for task in &mut self.tasks {
            if normalize_path_key(&task.repo) == key {
                task.policy.dirty = dirty;
            }
        }
        self
    }

    /// 为指定仓库替换操作（逐仓改选）。
    pub fn with_operation(mut self, repo: impl AsRef<Path>, operation: Operation) -> Self {
        let key = normalize_path_key(repo.as_ref());
        for task in &mut self.tasks {
            if normalize_path_key(&task.repo) == key {
                task.operation = operation.clone();
            }
        }
        self
    }

    /// 仅为指定仓库的 Push 任务显式开启 `--force-with-lease`。
    ///
    /// 其他仓库的 Push 任务保持各自 `force_with_lease` 值（默认 false）。
    pub fn with_force_with_lease(mut self, repo: impl AsRef<Path>) -> Self {
        let key = normalize_path_key(repo.as_ref());
        for task in &mut self.tasks {
            if normalize_path_key(&task.repo) == key
                && matches!(task.operation, Operation::Push { .. })
            {
                task.operation = Operation::Push {
                    force_with_lease: true,
                };
            }
        }
        self
    }

    /// 任务数。
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// 是否为空选择集。
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// 取扫描结果中显式选中的仓库（predicate 决定选择集；不自动加入其他仓库）。
    pub fn from_scan_report<F>(
        operation: Operation,
        report: &ScanReport,
        include: F,
    ) -> Self
    where
        F: Fn(&DiscoveredRepo) -> bool,
    {
        Self::new(
            operation,
            report
                .repos
                .iter()
                .filter(|repo| include(repo))
                .map(|repo| repo.path.clone()),
        )
    }

    /// 取扫描结果中所有已发现的非 bare 仓库（显式全选时的便捷构造）。
    pub fn from_discovered(operation: Operation, repos: &[DiscoveredRepo]) -> Self {
        Self::new(
            operation,
            repos.iter().map(|repo| repo.path.clone()),
        )
    }

    /// 取一个 RepoGroup 的主仓与 linked worktrees（submodules 不纳入独立任务，
    /// 其脏状态由主仓预检 `submodule_dirty` 捕获）。
    pub fn from_repo_group(operation: Operation, group: &RepoGroup) -> Self {
        let mut repos: Vec<PathBuf> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let candidates = std::iter::once(&group.main).chain(group.worktrees.iter());
        for path in candidates {
            if seen.insert(normalize_path_key(path)) {
                repos.push(path.clone());
            }
        }
        Self::new(operation, repos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_scan::RepoKind;

    fn discovered(path: PathBuf, name: &str) -> DiscoveredRepo {
        DiscoveredRepo {
            path,
            rel_path: PathBuf::from(name),
            kind: RepoKind::Repo,
            worktree_of: None,
            name: name.to_string(),
            gitdir: None,
            is_bare: false,
        }
    }

    #[test]
    fn workspace_scan_constructors_keep_selection_explicit_and_dedup_groups() {
        let unique = format!(
            "bosk-batch-request-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        let root = std::env::temp_dir().join(unique);
        let main = root.join("main");
        let worktree = root.join("wt");
        let submodule = root.join("sub");
        for dir in [&main, &worktree, &submodule] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let group = RepoGroup {
            main: main.clone(),
            worktrees: vec![worktree.clone(), worktree.clone()],
            submodules: vec![submodule.clone()],
        };
        let from_group = BatchRequest::from_repo_group(Operation::Fetch, &group);
        assert_eq!(from_group.tasks.len(), 2);
        assert_eq!(from_group.tasks[0].repo, main);
        assert_eq!(from_group.tasks[1].repo, worktree);
        assert!(
            from_group.tasks.iter().all(|task| task.repo != submodule),
            "submodule worktrees are represented via parent precheck, not separate tasks"
        );

        let discovered_repos = vec![discovered(main.clone(), "main"), discovered(submodule.clone(), "sub")];
        let from_discovered = BatchRequest::from_discovered(Operation::Status, &discovered_repos);
        assert_eq!(from_discovered.tasks.len(), 2);
        let report = ScanReport {
            root: root.clone(),
            repos: discovered_repos,
            groups: vec![group],
            stats: workspace_scan::ScanStats::default(),
        };
        let filtered = BatchRequest::from_scan_report(Operation::Fetch, &report, |repo| {
            repo.name == "main"
        });
        assert_eq!(filtered.tasks.len(), 1);
        assert_eq!(filtered.tasks[0].repo, main);
        let _ = std::fs::remove_dir_all(&root);
    }
}
