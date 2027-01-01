//! 仓库 gitdir / commondir 解析与规范化路径键。
//!
//! 与 `sync-scheduler` 的独立实现保持同一语义，但不修改既有 crate：
//! - `.git` 目录 → 普通仓库 gitdir；
//! - `.git` 文件（`gitdir: <path>`）→ linked worktree / submodule gitdir；
//! - gitdir 下的 `commondir` 文件 → 共享对象库目录（linked worktree 指向
//!   主仓 `.git`），因此主仓与同组 worktree 得到相同 `lock_key`；
//! - bare 仓库（`HEAD` + `objects`）→ gitdir 即仓库目录。
//!
//! 路径规范化用于锁键与选择集键：统一分隔符、去掉 `\\?\` 前缀、Windows
//! 下 ASCII 小写（路径比较大小写不敏感）。

use std::fs;
use std::path::{Path, PathBuf};

/// 解析出的仓库布局：gitdir、共享 commondir 与锁键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoLayout {
    /// 调用方给出的仓库工作区（或 bare）路径，原样保留用于结果展示。
    pub repo: PathBuf,
    /// 规范化后的 gitdir。
    pub gitdir: PathBuf,
    /// 共享对象库目录（普通仓库 = gitdir；worktree = commondir 目标）。
    pub common_dir: PathBuf,
    /// 每仓库互斥锁键（规范化仓库路径）。
    pub repo_key: String,
    /// 每 gitdir 串行锁键（规范化 commondir 路径）。
    pub lock_key: String,
}

/// 规范化路径比较键（canonicalize 可用时解析符号链接，否则按绝对路径规范化）。
pub fn normalize_path_key(path: &Path) -> String {
    let resolved = canonical_or_abs(path, &std::env::current_dir().unwrap_or_default());
    key_from_path(&resolved)
}

/// 解析仓库布局（不 spawn git 进程，纯路径/文件读取）。
pub fn resolve_repo_layout(repo: &Path) -> RepoLayout {
    let repo_path = repo.to_path_buf();
    let dot_git = repo_path.join(".git");
    let gitdir_raw = if dot_git.is_file() {
        parse_gitdir_file(&dot_git)
            .map(|target| {
                if target.is_absolute() {
                    target
                } else {
                    repo_path.join(target)
                }
            })
            .unwrap_or(dot_git)
    } else if dot_git.is_dir() {
        dot_git
    } else if repo_path.join("HEAD").is_file() && repo_path.join("objects").is_dir() {
        repo_path.clone()
    } else {
        dot_git
    };
    let gitdir = canonical_or_abs(&gitdir_raw, &repo_path);
    let common_raw = match fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let trimmed = text.trim();
            let relative = PathBuf::from(trimmed);
            if relative.is_absolute() {
                relative
            } else {
                gitdir.join(relative)
            }
        }
        Err(_) => gitdir.clone(),
    };
    let common_dir = canonical_or_abs(&common_raw, &gitdir);
    let repo_abs = canonical_or_abs(&repo_path, &repo_path);
    RepoLayout {
        repo: repo_path,
        gitdir,
        common_dir: common_dir.clone(),
        repo_key: key_from_path(&repo_abs),
        lock_key: key_from_path(&common_dir),
    }
}

fn parse_gitdir_file(path: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(path).ok()?;
    let first_line = text.lines().next()?;
    let line = first_line.trim_start_matches('\u{feff}').trim();
    let rest = line.strip_prefix("gitdir:")?.trim();
    if rest.is_empty() {
        None
    } else {
        Some(PathBuf::from(rest))
    }
}

fn canonical_or_abs(path: &Path, base: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        canonical
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn key_from_path(path: &Path) -> String {
    let mut key = path.to_string_lossy().replace('\\', "/");
    if let Some(rest) = key.strip_prefix("//?/UNC/") {
        key = format!("//{rest}");
    } else if let Some(rest) = key.strip_prefix("//?/") {
        key = rest.to_string();
    }
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    #[cfg(windows)]
    {
        key.make_ascii_lowercase();
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_slash_normalized_and_trailing_slash_free() {
        let key = key_from_path(Path::new(r"C:\Work\Repo\.git\"));
        assert!(!key.contains('\\'));
        assert!(!key.ends_with('/'));
        assert!(key.contains('/'));
        #[cfg(windows)]
        assert_eq!(key, "c:/work/repo/.git");
    }
}
