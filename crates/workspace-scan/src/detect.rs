//! `.git` 目录/文件识别与 gitdir 纯路径解析（不 spawn 进程）。

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::error::ScanError;
use crate::path_util::normalize_path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitFileKind {
    Worktree { main: PathBuf },
    Submodule { main: PathBuf },
    Other { gitdir: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitFileError {
    MissingGitdirLine,
    EmptyGitdirPath,
}

impl fmt::Display for GitFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingGitdirLine => write!(f, "missing `gitdir:` line"),
            Self::EmptyGitdirPath => write!(f, "empty gitdir path"),
        }
    }
}

impl std::error::Error for GitFileError {}

/// 解析 `.git` 文件内容（首行 `gitdir: <path>`），相对路径基于 `repo_dir`。
pub fn parse_gitdir_contents(repo_dir: &Path, contents: &str) -> Result<GitFileKind, GitFileError> {
    let first_line = contents.lines().next().unwrap_or("");
    let line = first_line.trim_start_matches('\u{feff}').trim();
    let raw = line
        .strip_prefix("gitdir:")
        .ok_or(GitFileError::MissingGitdirLine)?
        .trim();
    if raw.is_empty() {
        return Err(GitFileError::EmptyGitdirPath);
    }
    let raw_path = Path::new(raw);
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        repo_dir.join(raw_path)
    };
    let gitdir = normalize_path(&joined);
    Ok(classify_gitdir(gitdir))
}

fn classify_gitdir(gitdir: PathBuf) -> GitFileKind {
    let components: Vec<Component<'_>> = gitdir.components().collect();
    for i in 0..components.len() {
        let Component::Normal(name) = components[i] else {
            continue;
        };
        if !equals_segment(name, ".git") {
            continue;
        }
        let Some(Component::Normal(next)) = components.get(i + 1) else {
            continue;
        };
        let is_worktrees = equals_segment(next, "worktrees");
        let is_modules = equals_segment(next, "modules");
        if !is_worktrees && !is_modules {
            continue;
        }
        let mut main = PathBuf::new();
        for component in &components[..i] {
            main.push(component.as_os_str());
        }
        if is_worktrees {
            return GitFileKind::Worktree { main };
        }
        return GitFileKind::Submodule { main };
    }
    GitFileKind::Other { gitdir }
}

fn equals_segment(a: &std::ffi::OsStr, b: &str) -> bool {
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// bare 仓库的 `HEAD` 形态检查：`ref: ...` 或 40/64 位十六进制提交 ID。
pub(crate) fn is_bare_head(head_path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(head_path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    if trimmed.starts_with("ref:") {
        return trimmed.len() > 4;
    }
    (trimmed.len() == 40 || trimmed.len() == 64)
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 可选复核 API：当 `.git` 文件指向未知路径而按普通仓库处理时，调用方可在
/// “打开”阶段用 `git rev-parse --show-toplevel` 复核真实仓库根。
/// 扫描器自身不调用此函数（保持扫描全程纯路径解析、不 spawn 进程）。
pub fn verify_toplevel_with_git(repo_dir: &Path) -> Result<PathBuf, ScanError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|source| ScanError::Io {
            path: repo_dir.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        return Err(ScanError::GitVerify {
            path: repo_dir.to_path_buf(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(ScanError::GitVerify {
            path: repo_dir.to_path_buf(),
            message: "git rev-parse --show-toplevel returned empty output".into(),
        });
    }
    Ok(PathBuf::from(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_absolute_worktree_gitdir() {
        let main = if cfg!(windows) {
            PathBuf::from(r"C:\ws\main")
        } else {
            PathBuf::from("/ws/main")
        };
        let repo = main.join("wt");
        let gitdir = main.join(".git").join("worktrees").join("wt");
        let contents = format!("gitdir: {}\n", gitdir.display());
        let parsed = parse_gitdir_contents(&repo, &contents).unwrap();
        assert_eq!(parsed, GitFileKind::Worktree { main });
    }

    #[test]
    fn parses_relative_submodule_gitdir() {
        let base = PathBuf::from("x").join("sub");
        let parsed = parse_gitdir_contents(&base, "gitdir: ../.git/modules/libs/sub\n").unwrap();
        assert_eq!(
            parsed,
            GitFileKind::Submodule {
                main: normalize_path(Path::new("x"))
            }
        );
    }

    #[test]
    fn parses_other_gitdir() {
        let base = PathBuf::from("x").join("repo");
        let parsed = parse_gitdir_contents(&base, "gitdir: ../elsewhere/meta\r\n").unwrap();
        match parsed {
            GitFileKind::Other { gitdir } => {
                assert_eq!(gitdir, normalize_path(Path::new("x/elsewhere/meta")));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_missing_or_empty_gitdir() {
        assert_eq!(
            parse_gitdir_contents(Path::new("r"), "# not a gitdir\n"),
            Err(GitFileError::MissingGitdirLine)
        );
        assert_eq!(
            parse_gitdir_contents(Path::new("r"), "gitdir:   \n"),
            Err(GitFileError::EmptyGitdirPath)
        );
    }
}
