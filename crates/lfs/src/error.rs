//! Error model for Git LFS detection.

use std::fmt;
use std::path::PathBuf;

/// Git LFS detection error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfsError {
    /// `git lfs` is not usable: the configured git binary could not be spawned
    /// or `git lfs version` exited non-zero (for example because `git-lfs` is
    /// not installed). Bosk never installs Git LFS automatically.
    NotInstalled {
        /// Program name or path that was attempted.
        program: String,
        /// Underlying reason / captured first output line.
        message: String,
    },
    /// A git subprocess ran but failed in an unexpected way.
    CommandFailed {
        context: &'static str,
        program: String,
        args: Vec<String>,
        exit_code: Option<i32>,
        message: String,
    },
    /// File-system failure while scanning a repository.
    Io {
        context: &'static str,
        path: Option<PathBuf>,
        message: String,
    },
    /// Tool output could not be parsed.
    Parse {
        context: &'static str,
        message: String,
    },
}

impl fmt::Display for LfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled { program, message } => write!(
                f,
                "Git LFS is not installed or not available via `{program}`: {message}; \
                 install git-lfs from https://git-lfs.com and run `git lfs install`"
            ),
            Self::CommandFailed {
                context,
                program,
                args,
                exit_code,
                message,
            } => write!(
                f,
                "{context}: `{program} {}` failed{}: {}",
                args.join(" "),
                exit_code
                    .map(|code| format!(" (exit {code})"))
                    .unwrap_or_default(),
                message.trim()
            ),
            Self::Io {
                context,
                path,
                message,
            } => match path {
                Some(path) => write!(f, "{context}: I/O error on {}: {message}", path.display()),
                None => write!(f, "{context}: I/O error: {message}"),
            },
            Self::Parse { context, message } => {
                write!(f, "{context}: failed to parse output: {message}")
            }
        }
    }
}

impl std::error::Error for LfsError {}
