//! git porcelain / 状态输出解析器。

use std::path::PathBuf;

use crate::error::GroupError;
use crate::model::{SubmoduleInfo, SubmoduleState, WorktreeInfo};

fn parse_error(context: &'static str, message: impl Into<String>) -> GroupError {
    GroupError::Parse {
        context,
        message: message.into(),
    }
}

/// 解析 `git worktree list --porcelain` 输出。
///
/// 每个 stanza 以空行分隔，字段：
/// `worktree <path>`、`HEAD <sha>`、`branch <ref>`、`bare`、`detached`、
/// `locked [<reason>]`、`prunable [<reason>]`。未知字段忽略（向前兼容）。
pub fn parse_worktree_list(text: &str) -> Result<Vec<WorktreeInfo>, GroupError> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            if path.is_empty() {
                return Err(parse_error("worktree list", "empty worktree path"));
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path),
                head: None,
                branch: None,
                bare: false,
                detached: false,
                locked: None,
                prunable: None,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            return Err(parse_error(
                "worktree list",
                format!("field before any worktree stanza: {line:?}"),
            ));
        };
        if let Some(head) = line.strip_prefix("HEAD ") {
            let head = head.trim();
            if !head.is_empty() {
                entry.head = Some(head.to_owned());
            }
        } else if let Some(branch) = line.strip_prefix("branch ") {
            let branch = branch.trim();
            if !branch.is_empty() {
                entry.branch = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_owned(),
                );
            }
        } else if line == "bare" {
            entry.bare = true;
        } else if line == "detached" {
            entry.detached = true;
        } else if line == "locked" {
            entry.locked = Some(String::new());
        } else if let Some(reason) = line.strip_prefix("locked ") {
            entry.locked = Some(reason.to_owned());
        } else if line == "prunable" {
            entry.prunable = Some(String::new());
        } else if let Some(reason) = line.strip_prefix("prunable ") {
            entry.prunable = Some(reason.to_owned());
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
    Ok(entries)
}

/// 解析 `git submodule status` 输出。
///
/// 每行格式：`<prefix><sha> <path>[ (<describe>)]`，`prefix` 为空格（干净）、
/// `-`（未初始化）、`+`（检出提交与父仓 index 不一致）或 `U`（合并冲突）。
pub fn parse_submodule_status(text: &str) -> Result<Vec<SubmoduleInfo>, GroupError> {
    let mut entries = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        let state = match line.as_bytes()[0] {
            b' ' => SubmoduleState::Clean,
            b'-' => SubmoduleState::Uninitialized,
            b'+' => SubmoduleState::Modified,
            b'U' => SubmoduleState::Conflict,
            other => {
                return Err(parse_error(
                    "submodule status",
                    format!("unknown status prefix {:?} in line {line:?}", other as char),
                ));
            }
        };
        let rest = &line[1..];
        let Some((sha, remainder)) = rest.split_once(' ') else {
            return Err(parse_error(
                "submodule status",
                format!("missing path in line {line:?}"),
            ));
        };
        if sha.is_empty() || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(parse_error(
                "submodule status",
                format!("invalid sha {sha:?} in line {line:?}"),
            ));
        }
        let (path, describe) = split_describe(remainder);
        if path.is_empty() {
            return Err(parse_error(
                "submodule status",
                format!("empty path in line {line:?}"),
            ));
        }
        entries.push(SubmoduleInfo {
            path: path.to_owned(),
            sha: sha.to_owned(),
            state,
            describe: describe.map(str::to_owned),
            uninitialized: state == SubmoduleState::Uninitialized,
            modified: state == SubmoduleState::Modified,
        });
    }
    Ok(entries)
}

fn split_describe(remainder: &str) -> (&str, Option<&str>) {
    if remainder.ends_with(')')
        && let Some(open) = remainder.rfind(" (")
    {
        return (
            &remainder[..open],
            Some(&remainder[open + 2..remainder.len() - 1]),
        );
    }
    (remainder, None)
}

/// `git diff-tree -r --raw -z` 中的一条 gitlink 变更。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitlinkEntry {
    pub(crate) path: String,
    pub(crate) old_sha: String,
    pub(crate) new_sha: String,
}

/// 解析 `git diff-tree -r --no-commit-id --raw -z --no-abbrev <a> <b> --`
/// 的 NUL 分隔输出，只保留模式为 `160000`（gitlink/submodule）的条目。
pub(crate) fn parse_gitlink_diff_z(text: &str) -> Result<Vec<GitlinkEntry>, GroupError> {
    let mut tokens = text.split('\0').filter(|token| !token.is_empty());
    let mut entries = Vec::new();
    while let Some(header) = tokens.next() {
        let Some(header) = header.strip_prefix(':') else {
            return Err(parse_error(
                "diff-tree",
                format!("expected ':' raw diff header, got {header:?}"),
            ));
        };
        let fields: Vec<&str> = header.split(' ').collect();
        if fields.len() < 5 {
            return Err(parse_error(
                "diff-tree",
                format!("raw diff header has fewer than 5 fields: {header:?}"),
            ));
        }
        let old_mode = fields[0];
        let new_mode = fields[1];
        let old_sha = fields[2];
        let new_sha = fields[3];
        let status = fields[4];
        let first_path = tokens
            .next()
            .ok_or_else(|| parse_error("diff-tree", "missing path token after raw diff header"))?;
        let path = if status.starts_with('R') || status.starts_with('C') {
            // 重命名/复制在 -z 下跟两个路径：旧路径、新路径。
            tokens
                .next()
                .ok_or_else(|| {
                    parse_error(
                        "diff-tree",
                        "missing destination path token for rename/copy",
                    )
                })?
                .to_owned()
        } else {
            first_path.to_owned()
        };
        if old_mode == "160000" || new_mode == "160000" {
            entries.push(GitlinkEntry {
                path,
                old_sha: old_sha.to_owned(),
                new_sha: new_sha.to_owned(),
            });
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_worktree_porcelain_with_lock_reason_and_prunable() {
        let text = concat!(
            "worktree C:/repo\n",
            "HEAD 1111111111111111111111111111111111111111\n",
            "branch refs/heads/main\n",
            "\n",
            "worktree C:/repo-wt\n",
            "HEAD 2222222222222222222222222222222222222222\n",
            "branch refs/heads/feature/x\n",
            "locked hold for review\n",
            "\n",
            "worktree C:/repo-gone\n",
            "HEAD 3333333333333333333333333333333333333333\n",
            "detached\n",
            "prunable gitdir file points to non-existent location\n",
            "\n",
            "worktree C:/bare.git\n",
            "bare\n",
        );
        let entries = parse_worktree_list(text).expect("parse worktree list");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].path, PathBuf::from("C:/repo"));
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert_eq!(entries[0].locked, None);
        assert_eq!(entries[1].branch.as_deref(), Some("feature/x"));
        assert_eq!(entries[1].lock_reason(), Some("hold for review"));
        assert_eq!(
            entries[2].lock_reason(),
            None,
            "detached entry must not be locked"
        );
        assert!(entries[2].detached);
        assert_eq!(
            entries[2].prunable.as_deref(),
            Some("gitdir file points to non-existent location")
        );
        assert!(entries[3].bare);
        assert_eq!(entries[3].head, None);
        assert!(!entries[3].detached);
    }

    #[test]
    fn parses_submodule_status_prefixes() {
        let text = concat!(
            " 1111111111111111111111111111111111111111 clean (heads/main)\n",
            "-2222222222222222222222222222222222222222 uninit\n",
            "+3333333333333333333333333333333333333333 mod (v1.0-2-gabc)\n",
            "U4444444444444444444444444444444444444444 conflict\n",
        );
        let entries = parse_submodule_status(text).expect("parse submodule status");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].state, SubmoduleState::Clean);
        assert_eq!(entries[0].path, "clean");
        assert_eq!(entries[0].sha, "1111111111111111111111111111111111111111");
        assert_eq!(entries[0].describe.as_deref(), Some("heads/main"));
        assert!(!entries[0].uninitialized && !entries[0].modified);
        assert_eq!(entries[1].state, SubmoduleState::Uninitialized);
        assert!(entries[1].uninitialized);
        assert!(!entries[1].modified);
        assert_eq!(entries[1].describe, None);
        assert_eq!(entries[2].state, SubmoduleState::Modified);
        assert!(entries[2].modified);
        assert_eq!(entries[2].describe.as_deref(), Some("v1.0-2-gabc"));
        assert_eq!(entries[3].state, SubmoduleState::Conflict);
        assert!(entries[3].conflict());
    }

    #[test]
    fn parses_gitlink_diff_z_with_add_modify_and_ignores_regular_files() {
        let text = concat!(
            ":000000 100644 0000000000000000000000000000000000000000 485540d7ad7473f697234cebe0b55016c5dc1b40 A\0b.txt\0",
            ":000000 160000 0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 A\0sub\0",
            ":160000 160000 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 M\0sub\0",
        );
        let entries = parse_gitlink_diff_z(text).expect("parse diff");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "sub");
        assert_eq!(
            entries[0].old_sha,
            "0000000000000000000000000000000000000000"
        );
        assert_eq!(
            entries[1].new_sha,
            "2222222222222222222222222222222222222222"
        );
    }
}
