//! 事件分类：把 notify 的绝对路径归为 refs / index / worktree / noise
//! 四类（issue #13：refs vs worktree vs index 三类可独立触发，噪音不进批）。

use std::path::{Path, PathBuf};

/// `.git` 内被视为「状态」的单层文件（变化归 refs 类）。
pub const GIT_STATE_FILES: &[&str] = &[
    "HEAD",
    "packed-refs",
    "MERGE_HEAD",
    "ORIG_HEAD",
    "FETCH_HEAD",
    "REBASE_HEAD",
    "REVERT_HEAD",
    "CHERRY_PICK_HEAD",
    "BISECT_LOG",
];

/// 分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeClass {
    /// HEAD / refs/ / packed-refs / MERGE_HEAD 等引用状态变化。
    Refs,
    /// `.git/index` 变化。
    Index,
    /// 工作区文件变化（附仓库相对路径，可能为 None 表示无法定位）。
    Worktree,
    /// 噪音：`.git/objects/**`、`*.lock` 抖动、`.git` 非状态文件、
    /// 剪枝目录（target/node_modules/…）等，直接丢弃。
    Noise,
}

/// 单条事件的分类结果。
#[derive(Debug, Clone)]
pub struct ClassifiedEvent {
    pub class: ChangeClass,
    /// worktree 事件的仓库相对路径（`/` 分隔）；其他类为 None。
    pub rel_path: Option<String>,
}

/// 路径分类器：持有仓库根 / 真实 gitdir / 剪枝清单。
#[derive(Debug, Clone)]
pub struct PathClassifier {
    root: PathBuf,
    git_dir: Option<PathBuf>,
    prune_dirs: Vec<String>,
}

impl PathClassifier {
    /// `git_dir`：`.git` 目录（仓库内）或 linked worktree 的真实 gitdir
    /// （可在仓库外）；无 git 信息时传 None（纯目录监听）。
    pub fn new(root: PathBuf, git_dir: Option<PathBuf>, prune_dirs: Vec<String>) -> Self {
        Self {
            root,
            git_dir,
            prune_dirs,
        }
    }

    /// 分类一条绝对路径。无法归入仓库根 / gitdir 前缀的路径按无定位的
    /// worktree 变化处理（保守：宁可多刷一次，不漏刷）。
    pub fn classify(&self, path: &Path) -> ClassifiedEvent {
        if let Some(git_dir) = &self.git_dir
            && let Ok(rel) = path.strip_prefix(git_dir)
        {
            return self.classify_git_rel(rel);
        }
        if let Ok(rel) = path.strip_prefix(&self.root) {
            if rel.components().next().map(|c| c.as_os_str() == ".git") == Some(true) {
                // git_dir 未知但事件落在 <root>/.git 下：按 git 内部规则处理。
                return self.classify_git_rel(rel);
            }
            return self.classify_worktree_rel(rel);
        }
        ClassifiedEvent {
            class: ChangeClass::Worktree,
            rel_path: None,
        }
    }

    /// `.git` 内部：objects/ 与 `*.lock` 是噪音；refs/、logs/ 与单层状态
    /// 文件归 refs；index 归 index；其余（COMMIT_EDITMSG、hooks、config、
    /// description、info/…）是非状态文件，丢弃。
    fn classify_git_rel(&self, rel: &Path) -> ClassifiedEvent {
        let rel_str = to_slash(rel);
        if rel_str.is_empty() {
            return noise();
        }
        let file_name = rel.file_name().map(|n| n.to_string_lossy().into_owned());
        if file_name.as_deref().is_some_and(|n| n.ends_with(".lock")) {
            return noise(); // index.lock / refs/.../xx.lock 抖动：锁文件本体不算变更。
        }
        let first = rel_str.split('/').next().unwrap_or("");
        if first == "objects" {
            return noise(); // 对象库临时写（gc/fsck/add 写 loose object）。
        }
        if first == "refs" || first == "logs" {
            return refs(); // refs/** 与 reflog 都映射到引用状态变化。
        }
        if GIT_STATE_FILES.contains(&first) {
            return refs();
        }
        if first == "index" {
            return index();
        }
        noise()
    }

    /// 工作区：剪枝目录（任一路径分量命中）丢弃，其余保留相对路径。
    fn classify_worktree_rel(&self, rel: &Path) -> ClassifiedEvent {
        let rel_str = to_slash(rel);
        if rel_str.is_empty() {
            return noise(); // 仓库根自身的元数据抖动。
        }
        let pruned = rel.components().any(|c| {
            let name = c.as_os_str().to_str();
            name.is_some_and(|n| self.prune_dirs.iter().any(|p| p == n))
        });
        if pruned {
            return noise();
        }
        ClassifiedEvent {
            class: ChangeClass::Worktree,
            rel_path: Some(rel_str),
        }
    }
}

fn refs() -> ClassifiedEvent {
    ClassifiedEvent {
        class: ChangeClass::Refs,
        rel_path: None,
    }
}

fn index() -> ClassifiedEvent {
    ClassifiedEvent {
        class: ChangeClass::Index,
        rel_path: None,
    }
}

fn noise() -> ClassifiedEvent {
    ClassifiedEvent {
        class: ChangeClass::Noise,
        rel_path: None,
    }
}

/// 相对路径统一 `/` 分隔（Windows 反斜杠归一，参照既有路径教训）。
fn to_slash(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classifier() -> PathClassifier {
        PathClassifier::new(
            PathBuf::from("/repo"),
            Some(PathBuf::from("/repo/.git")),
            vec!["target".into(), "node_modules".into()],
        )
    }

    #[test]
    fn git_state_files_classify_as_refs() {
        let c = classifier();
        for rel in [
            "HEAD",
            "packed-refs",
            "MERGE_HEAD",
            "refs/heads/main",
            "logs/HEAD",
        ] {
            let ev = c.classify(&PathBuf::from("/repo/.git").join(rel));
            assert_eq!(ev.class, ChangeClass::Refs, "path: {rel}");
            assert_eq!(ev.rel_path, None);
        }
    }

    #[test]
    fn git_index_classifies_as_index() {
        let c = classifier();
        let ev = c.classify(Path::new("/repo/.git/index"));
        assert_eq!(ev.class, ChangeClass::Index);
    }

    #[test]
    fn git_noise_is_dropped() {
        let c = classifier();
        for rel in [
            "objects/ab/cdef",
            "objects/pack/pack-xyz.pack",
            "index.lock",
            "refs/heads/main.lock",
            "COMMIT_EDITMSG",
            "config",
            "description",
            "hooks/pre-commit",
            "info/exclude",
        ] {
            let ev = c.classify(&PathBuf::from("/repo/.git").join(rel));
            assert_eq!(ev.class, ChangeClass::Noise, "path: {rel}");
        }
    }

    #[test]
    fn worktree_paths_are_relative_with_forward_slashes() {
        let c = classifier();
        let ev = c.classify(Path::new("/repo/src/nested/file.rs"));
        assert_eq!(ev.class, ChangeClass::Worktree);
        assert_eq!(ev.rel_path.as_deref(), Some("src/nested/file.rs"));
    }

    #[test]
    fn pruned_dirs_are_noise_at_any_depth() {
        let c = classifier();
        for rel in [
            "target/debug/x.bin",
            "node_modules/pkg/index.js",
            "src/target/junk",
        ] {
            let ev = c.classify(&PathBuf::from("/repo").join(rel));
            assert_eq!(ev.class, ChangeClass::Noise, "path: {rel}");
        }
    }

    #[test]
    fn unknown_prefix_falls_back_to_pathless_worktree() {
        let c = PathClassifier::new(PathBuf::from("/repo"), None, Vec::new());
        let ev = c.classify(Path::new("/elsewhere/file.txt"));
        assert_eq!(ev.class, ChangeClass::Worktree);
        assert_eq!(ev.rel_path, None);
    }

    #[test]
    fn linked_worktree_gitdir_outside_root_classifies() {
        // linked worktree：仓库根 /wt（.git 是文件），真实 gitdir 在主仓内。
        let c = PathClassifier::new(
            PathBuf::from("/wt"),
            Some(PathBuf::from("/main/.git/worktrees/wt")),
            Vec::new(),
        );
        let ev = c.classify(Path::new("/main/.git/worktrees/wt/HEAD"));
        assert_eq!(ev.class, ChangeClass::Refs);
        let ev = c.classify(Path::new("/main/.git/worktrees/wt/index"));
        assert_eq!(ev.class, ChangeClass::Index);
        let ev = c.classify(Path::new("/wt/src/lib.rs"));
        assert_eq!(ev.class, ChangeClass::Worktree);
        assert_eq!(ev.rel_path.as_deref(), Some("src/lib.rs"));
    }
}
