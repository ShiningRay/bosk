//! 冲突状态检测、冲突列表与三方 index 内容读取。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::error::{BlobStage, ConflictError};
use crate::git::{run_git_checked, run_git_raw};
use crate::merge::ThreeWayFile;

/// 读取单个 stage blob 的默认大小上限（512 KiB）；超过即拒绝读取。
///
/// docs/plan.md §10.6 的 AI 上下文另有单文件 ≤ 200KB 的发送前限制，
/// 这里只负责本地安全读取保护，避免把超大 blob 拉进内存/UI。
pub const DEFAULT_MAX_BLOB_BYTES: usize = 512 * 1024;

/// 进行中的 git 操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    /// `git merge`（`MERGE_HEAD`）。
    Merge,
    /// `git rebase`（`rebase-merge/` 或 `rebase-apply/`）。
    Rebase,
    /// `git cherry-pick`（`CHERRY_PICK_HEAD`）。
    CherryPick,
    /// `git revert`（`REVERT_HEAD`）。
    Revert,
}

impl OperationKind {
    /// 稳定短标签（命令/日志/断言）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }

    /// 检测该操作所依据的 gitdir 标记。
    pub fn marker(self) -> &'static str {
        match self {
            Self::Merge => "MERGE_HEAD",
            Self::Rebase => "rebase-merge/ or rebase-apply/",
            Self::CherryPick => "CHERRY_PICK_HEAD",
            Self::Revert => "REVERT_HEAD",
        }
    }
}

impl fmt::Display for OperationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// rebase 后端类型（`rebase --merge`/默认 merge 后端 vs `rebase --apply`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RebaseKind {
    /// `rebase-merge/`（现代默认 merge/sequencer 后端）。
    Merge,
    /// `rebase-apply/`（apply 后端，如 `--apply`）。
    Apply,
}

impl RebaseKind {
    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "rebase-merge",
            Self::Apply => "rebase-apply",
        }
    }
}

/// `detect_conflict_state` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictState {
    /// 进行中的操作类型。
    pub kind: OperationKind,
    /// 解析出的绝对 gitdir（兼容 linked worktree / `.git` 文件）。
    pub git_dir: PathBuf,
    /// rebase 时区分 `rebase-merge` / `rebase-apply`；其他操作恒为 `None`。
    pub rebase_kind: Option<RebaseKind>,
}

/// 面向 UI 的三方侧标签，避免 rebase 下 `ours` / `theirs` 直觉歧义。
///
/// 字段名与 git index stage 保持一致（ours = stage 2，theirs = stage 3），
/// **不交换语义**；由本函数给出无歧义的展示文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideLabels {
    /// base（stage 1）标签。
    pub base: &'static str,
    /// ours（stage 2）标签。
    pub ours: &'static str,
    /// theirs（stage 3）标签。
    pub theirs: &'static str,
}

/// 返回指定操作下的三方展示标签。
///
/// 关键事实（docs/plan.md §10.6 手动部分）：
/// - rebase 时 git 的 index stage 2（`ours`）是**当前 HEAD / upstream**
///   （正在 rebase 到的分支），stage 3（`theirs`）是**被重放的提交来源**
///   （分支原来的提交）。与日常 merge 的“ours=我的分支 / theirs=对方分支”
///   直觉相反，UI 必须用这里的标签而不是裸写 ours/theirs。
pub fn side_labels(kind: OperationKind) -> SideLabels {
    match kind {
        OperationKind::Merge => SideLabels {
            base: "共同祖先(base)",
            ours: "当前(HEAD)",
            theirs: "传入(merge 源)",
        },
        OperationKind::Rebase => SideLabels {
            base: "共同祖先(base)",
            ours: "当前(HEAD/upstream)",
            theirs: "传入(rebase 源)",
        },
        OperationKind::CherryPick => SideLabels {
            base: "共同祖先(base)",
            ours: "当前(HEAD)",
            theirs: "传入(cherry-pick 提交)",
        },
        OperationKind::Revert => SideLabels {
            base: "共同祖先(base)",
            ours: "当前(HEAD)",
            theirs: "传入(revert 目标)",
        },
    }
}

/// `list_conflicts` 的单个冲突路径条目（stage 1/2/3 的 OID）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictEntry {
    /// 仓库相对路径（`git ls-files -u -z` 原始路径）。
    pub path: String,
    /// stage 1（base）OID；缺失表示 base 无此文件（如 add/add）。
    pub base_oid: Option<String>,
    /// stage 2（ours）OID；缺失表示当前侧无此文件（delete/modify 等）。
    pub ours_oid: Option<String>,
    /// stage 3（theirs）OID；缺失表示传入侧无此文件（delete/modify 等）。
    pub theirs_oid: Option<String>,
}

impl ConflictEntry {
    /// 返回指定 stage 的 OID。
    pub fn oid(&self, stage: BlobStage) -> Option<&str> {
        match stage {
            BlobStage::Base => self.base_oid.as_deref(),
            BlobStage::Ours => self.ours_oid.as_deref(),
            BlobStage::Theirs => self.theirs_oid.as_deref(),
        }
    }
}

fn resolve_git_dir(repo: &Path) -> Result<PathBuf, ConflictError> {
    let raw = run_git_checked(repo, &["rev-parse", "--absolute-git-dir"], &[])?;
    let text = String::from_utf8(raw.stdout).map_err(|_| ConflictError::ParseGitOutput {
        command: "git rev-parse --absolute-git-dir".into(),
        detail: "stdout is not valid UTF-8".into(),
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ConflictError::ParseGitOutput {
            command: "git rev-parse --absolute-git-dir".into(),
            detail: "empty git dir".into(),
        });
    }
    Ok(PathBuf::from(trimmed))
}

/// 检测仓库中是否正在进行 merge / rebase / cherry-pick / revert。
///
/// 即使冲突条目已经被 `git add` 解决、只要操作尚未 continue/abort，仍返回
/// `Some(...)`；操作结束（或没有进行中的操作）返回 `None`。
pub fn detect_conflict_state(repo: &Path) -> Result<Option<ConflictState>, ConflictError> {
    let git_dir = resolve_git_dir(repo)?;
    if git_dir.join("rebase-merge").is_dir() {
        return Ok(Some(ConflictState {
            kind: OperationKind::Rebase,
            git_dir,
            rebase_kind: Some(RebaseKind::Merge),
        }));
    }
    if git_dir.join("rebase-apply").is_dir() {
        return Ok(Some(ConflictState {
            kind: OperationKind::Rebase,
            git_dir,
            rebase_kind: Some(RebaseKind::Apply),
        }));
    }
    if git_dir.join("MERGE_HEAD").is_file() {
        return Ok(Some(ConflictState {
            kind: OperationKind::Merge,
            git_dir,
            rebase_kind: None,
        }));
    }
    if git_dir.join("CHERRY_PICK_HEAD").is_file() {
        return Ok(Some(ConflictState {
            kind: OperationKind::CherryPick,
            git_dir,
            rebase_kind: None,
        }));
    }
    if git_dir.join("REVERT_HEAD").is_file() {
        return Ok(Some(ConflictState {
            kind: OperationKind::Revert,
            git_dir,
            rebase_kind: None,
        }));
    }
    Ok(None)
}

/// 用 `git ls-files -u -z` 列出冲突路径及 stage 1/2/3 的 OID。
///
/// 结果按路径字典序稳定排序；每个路径合并为一条 [`ConflictEntry`]，
/// 缺失的 stage 用 `None` 表示。
pub fn list_conflicts(repo: &Path) -> Result<Vec<ConflictEntry>, ConflictError> {
    let args = ["ls-files", "-u", "-z"];
    let raw = run_git_raw(repo, &args, &[])?;
    if !raw.success {
        return Err(crate::git::git_failure(repo, &args, raw));
    }
    let mut entries: BTreeMap<String, ConflictEntry> = BTreeMap::new();
    for record in raw.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err(ConflictError::ParseGitOutput {
                command: "git ls-files -u -z".into(),
                detail: "record without tab separator".into(),
            });
        };
        let header =
            std::str::from_utf8(&record[..tab]).map_err(|_| ConflictError::ParseGitOutput {
                command: "git ls-files -u -z".into(),
                detail: "non-UTF-8 record header".into(),
            })?;
        let mut fields = header.split_ascii_whitespace();
        let _mode = fields.next();
        let Some(oid) = fields.next() else {
            return Err(ConflictError::ParseGitOutput {
                command: "git ls-files -u -z".into(),
                detail: format!("missing oid in header {header:?}"),
            });
        };
        let Some(stage) = fields.next() else {
            return Err(ConflictError::ParseGitOutput {
                command: "git ls-files -u -z".into(),
                detail: format!("missing stage in header {header:?}"),
            });
        };
        let path = String::from_utf8_lossy(&record[tab + 1..]).into_owned();
        let entry = entries
            .entry(path.clone())
            .or_insert_with(|| ConflictEntry {
                path,
                base_oid: None,
                ours_oid: None,
                theirs_oid: None,
            });
        match stage {
            "1" => entry.base_oid = Some(oid.to_string()),
            "2" => entry.ours_oid = Some(oid.to_string()),
            "3" => entry.theirs_oid = Some(oid.to_string()),
            other => {
                return Err(ConflictError::ParseGitOutput {
                    command: "git ls-files -u -z".into(),
                    detail: format!("unexpected stage {other:?}"),
                });
            }
        }
    }
    Ok(entries.into_values().collect())
}

/// 读取冲突文件的三方内容（默认大小上限 [`DEFAULT_MAX_BLOB_BYTES`]）。
pub fn read_three_way_file(repo: &Path, path: &str) -> Result<ThreeWayFile, ConflictError> {
    read_three_way_file_with_limit(repo, path, DEFAULT_MAX_BLOB_BYTES)
}

/// 读取冲突文件的三方内容（自定义 blob 大小上限）。
pub fn read_three_way_file_with_limit(
    repo: &Path,
    path: &str,
    limit: usize,
) -> Result<ThreeWayFile, ConflictError> {
    let entries = list_conflicts(repo)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.path == path)
        .ok_or_else(|| ConflictError::PathNotConflicted {
            path: path.to_string(),
        })?;
    read_three_way_file_from_entry(repo, &entry, limit)
}

/// 从已获取的 [`ConflictEntry`] 读取三方内容（避免重复 `ls-files`）。
pub fn read_three_way_file_from_entry(
    repo: &Path,
    entry: &ConflictEntry,
    limit: usize,
) -> Result<ThreeWayFile, ConflictError> {
    Ok(ThreeWayFile {
        path: entry.path.clone(),
        base: read_stage_blob(
            repo,
            &entry.path,
            BlobStage::Base,
            entry.base_oid.as_deref(),
            limit,
        )?,
        ours: read_stage_blob(
            repo,
            &entry.path,
            BlobStage::Ours,
            entry.ours_oid.as_deref(),
            limit,
        )?,
        theirs: read_stage_blob(
            repo,
            &entry.path,
            BlobStage::Theirs,
            entry.theirs_oid.as_deref(),
            limit,
        )?,
    })
}

fn read_stage_blob(
    repo: &Path,
    path: &str,
    stage: BlobStage,
    oid: Option<&str>,
    limit: usize,
) -> Result<Option<String>, ConflictError> {
    let Some(oid) = oid else {
        return Ok(None);
    };
    let size_raw = run_git_checked(repo, &["cat-file", "-s", oid], &[])?;
    let size_text =
        String::from_utf8(size_raw.stdout).map_err(|_| ConflictError::ParseGitOutput {
            command: format!("git cat-file -s {oid}"),
            detail: "size output is not valid UTF-8".into(),
        })?;
    let size: u64 = size_text
        .trim()
        .parse()
        .map_err(|_| ConflictError::ParseGitOutput {
            command: format!("git cat-file -s {oid}"),
            detail: format!("invalid size {:?}", size_text.trim()),
        })?;
    if size > limit as u64 {
        return Err(ConflictError::BlobTooLarge {
            path: path.to_string(),
            stage,
            size,
            limit,
        });
    }
    let blob = run_git_checked(repo, &["cat-file", "blob", oid], &[])?;
    if blob.stdout.contains(&0) {
        return Err(ConflictError::BlobNotText {
            path: path.to_string(),
            stage,
            reason: "contains NUL byte (binary)",
        });
    }
    String::from_utf8(blob.stdout)
        .map(Some)
        .map_err(|_| ConflictError::BlobNotText {
            path: path.to_string(),
            stage,
            reason: "not valid UTF-8",
        })
}
