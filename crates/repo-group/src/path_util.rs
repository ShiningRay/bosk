//! 路径规范化与 gitdir / commondir 解析（不 spawn git 进程）。

use std::fs;
use std::path::{Path, PathBuf};

/// 规范化已存在路径：`canonicalize` 可用时解析符号链接并去掉 Windows `\\?\` 前缀。
pub(crate) fn normalize_existing_path(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| absolute_lexical(path));
    strip_verbatim(canonical)
}

/// 词法绝对路径（`canonicalize` 失败时的回退；相对路径基于当前目录）。
pub(crate) fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    }
}

/// 去掉 Windows verbatim 前缀（`\\?\C:\...` → `C:\...`，`\\?\UNC\...` → `\\...`）。
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// 规范化路径比较键：统一 `/` 分隔、去尾部 `/`、Windows 下 ASCII 小写。
pub(crate) fn key_from_path(path: &Path) -> String {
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

/// 路径比较键（已存在路径先 canonicalize）。
pub(crate) fn path_key(path: &Path) -> String {
    key_from_path(&normalize_existing_path(path))
}

/// 比较两个路径是否指向同一位置（Windows 大小写不敏感）。
pub(crate) fn paths_equal(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// 解析仓库的共享 gitdir（commondir）：linked worktree 与主仓得到同一目录。
pub(crate) fn resolve_common_gitdir(repo: &Path) -> PathBuf {
    let repo_abs = absolute_lexical(repo);
    let dot_git = repo_abs.join(".git");
    let gitdir_raw = if dot_git.is_file() {
        parse_gitdir_file(&dot_git)
            .map(|target| {
                if target.is_absolute() {
                    target
                } else {
                    repo_abs.join(target)
                }
            })
            .unwrap_or(dot_git)
    } else if dot_git.is_dir() {
        dot_git
    } else if repo_abs.join("HEAD").is_file() && repo_abs.join("objects").is_dir() {
        // bare 仓库：仓库目录本身就是 gitdir。
        repo_abs.clone()
    } else {
        dot_git
    };
    let gitdir = canonical_or_abs(&gitdir_raw, &repo_abs);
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
    canonical_or_abs(&common_raw, &gitdir)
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
        strip_verbatim(canonical)
    } else if path.is_absolute() {
        strip_verbatim(path.to_path_buf())
    } else {
        strip_verbatim(base.join(path))
    }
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
