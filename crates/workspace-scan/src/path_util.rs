//! 纯路径工具：词法规范化、跨平台排序/比较键、Windows `\\?\` 前缀剥离。

use std::path::{Component, Path, PathBuf};

/// 词法规范化路径（不访问文件系统、不解析符号链接）：
/// 去掉 `.`，消解 `..`，统一平台分隔符；绝对路径不会越过根。
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// 路径比较/排序键：统一 `/` 分隔；Windows 下大小写不敏感。
pub(crate) fn path_key(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

#[cfg(windows)]
pub(crate) fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_removes_dot_and_parent() {
        let p = normalize_path(Path::new("a/./b/../c"));
        assert_eq!(p, PathBuf::from("a").join("c"));
    }

    #[test]
    fn normalize_absolute_does_not_escape_root() {
        let base = if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("/")
        };
        let p = normalize_path(&base.join("../../x"));
        assert_eq!(p, base.join("x"));
    }
}
