//! 冲突解决器错误类型。

use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::state::OperationKind;

/// 三方内容读取时对应的 git index stage。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlobStage {
    /// stage 1：共同祖先（base）。
    Base,
    /// stage 2：ours（注意 rebase 下是当前 HEAD / upstream）。
    Ours,
    /// stage 3：theirs（注意 rebase 下是被重放的提交来源）。
    Theirs,
}

impl BlobStage {
    /// git index stage 编号（1 / 2 / 3）。
    pub fn index(self) -> u8 {
        match self {
            Self::Base => 1,
            Self::Ours => 2,
            Self::Theirs => 3,
        }
    }

    /// 稳定短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Ours => "ours",
            Self::Theirs => "theirs",
        }
    }
}

impl fmt::Display for BlobStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.index(), self.label())
    }
}

/// 冲突解决器错误。
#[derive(Debug)]
pub enum ConflictError {
    /// 文件系统读写失败。
    Io {
        /// 出错路径。
        path: PathBuf,
        /// 底层错误。
        source: io::Error,
    },
    /// git 子进程未能启动。
    Spawn {
        /// 尝试执行的参数数组（含 `git`）。
        argv: Vec<String>,
        /// 底层错误。
        source: io::Error,
    },
    /// git 以非零状态退出。
    Git {
        /// 实际执行的参数数组。
        argv: Vec<String>,
        /// 退出码。
        code: Option<i32>,
        /// 标准输出。
        stdout: String,
        /// 标准错误。
        stderr: String,
    },
    /// 给定路径不是 git 仓库。
    NotARepository {
        /// 仓库路径。
        repo: PathBuf,
    },
    /// 请求继续/中止的操作当前并未进行。
    NoOperationInProgress {
        /// 仓库路径。
        repo: PathBuf,
        /// 请求的操作类型。
        requested: OperationKind,
    },
    /// 当前进行中的操作与请求的类型不一致。
    OperationMismatch {
        /// 请求的操作类型。
        requested: OperationKind,
        /// 实际检测到的操作类型。
        detected: OperationKind,
    },
    /// 路径不是安全的仓库相对路径（为空、绝对路径或含 `..` / `.`）。
    InvalidPath {
        /// 被拒绝的路径。
        path: String,
        /// 拒绝原因。
        reason: &'static str,
    },
    /// blob 超过大小上限（读取前先 `git cat-file -s` 探测）。
    BlobTooLarge {
        /// 冲突路径。
        path: String,
        /// 对应 stage。
        stage: BlobStage,
        /// blob 字节数。
        size: u64,
        /// 上限字节数。
        limit: usize,
    },
    /// blob 不是 UTF-8 文本（或包含 NUL 字节）。
    BlobNotText {
        /// 冲突路径。
        path: String,
        /// 对应 stage。
        stage: BlobStage,
        /// 具体原因。
        reason: &'static str,
    },
    /// 请求路径不在冲突列表中。
    PathNotConflicted {
        /// 请求的仓库相对路径。
        path: String,
    },
    /// git 输出格式无法解析。
    ParseGitOutput {
        /// 命令描述。
        command: String,
        /// 解析失败细节。
        detail: String,
    },
    /// 解析结果仍有未处理的冲突 hunk，拒绝落盘。
    UnresolvedHunks {
        /// 冲突路径。
        path: String,
        /// 未处理的 hunk id。
        hunk_ids: Vec<usize>,
    },
}

impl fmt::Display for ConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
            Self::Spawn { argv, source } => {
                write!(f, "failed to spawn `{}`: {source}", argv.join(" "))
            }
            Self::Git {
                argv,
                code,
                stdout,
                stderr,
            } => {
                write!(f, "`{}` failed (exit {code:?})", argv.join(" "))?;
                if !stderr.trim().is_empty() {
                    write!(f, "\nstderr:\n{}", stderr.trim_end())?;
                }
                if !stdout.trim().is_empty() {
                    write!(f, "\nstdout:\n{}", stdout.trim_end())?;
                }
                Ok(())
            }
            Self::NotARepository { repo } => {
                write!(f, "not a git repository: {}", repo.display())
            }
            Self::NoOperationInProgress { repo, requested } => write!(
                f,
                "no {requested} operation in progress in {}",
                repo.display()
            ),
            Self::OperationMismatch {
                requested,
                detected,
            } => write!(
                f,
                "requested {requested} operation but {detected} is in progress"
            ),
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid repository-relative path {path:?}: {reason}")
            }
            Self::BlobTooLarge {
                path,
                stage,
                size,
                limit,
            } => write!(
                f,
                "blob for {path} (stage {stage}) is {size} bytes, exceeds limit {limit}"
            ),
            Self::BlobNotText {
                path,
                stage,
                reason,
            } => {
                write!(f, "blob for {path} (stage {stage}) is not text: {reason}")
            }
            Self::PathNotConflicted { path } => {
                write!(f, "path is not in conflict: {path}")
            }
            Self::ParseGitOutput { command, detail } => {
                write!(f, "failed to parse output of `{command}`: {detail}")
            }
            Self::UnresolvedHunks { path, hunk_ids } => write!(
                f,
                "cannot apply resolution for {path}: unresolved conflict hunks {hunk_ids:?}"
            ),
        }
    }
}

impl std::error::Error for ConflictError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Spawn { source, .. } => Some(source),
            _ => None,
        }
    }
}
