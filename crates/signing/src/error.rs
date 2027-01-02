//! Error model for signing helpers.

use std::fmt;
use std::path::PathBuf;

/// Signing operation error. All variants carry a human-readable message with
/// enough context (program, key, path, exit code) to show in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigningError {
    /// A required external tool (`gpg`, `ssh-keygen`, ...) named by `program`
    /// could not be spawned because it was not found.
    ToolNotFound {
        /// Program name or path that was attempted.
        program: String,
        /// What the crate was trying to do.
        context: &'static str,
    },
    /// A subprocess ran but exited non-zero.
    CommandFailed {
        /// What the crate was trying to do.
        context: &'static str,
        /// Program that failed.
        program: String,
        /// Arguments passed to the program.
        args: Vec<String>,
        /// Exit code when available.
        exit_code: Option<i32>,
        /// Captured stderr (or combined output details).
        message: String,
    },
    /// Caller-supplied argument failed validation before spawning a process.
    InvalidInput {
        /// What the crate was trying to do.
        context: &'static str,
        /// Why the input was rejected.
        message: String,
    },
    /// An existing git config value could not be parsed.
    InvalidConfigValue {
        /// git config key.
        key: String,
        /// Raw value read from git.
        value: String,
        /// Why the value was rejected.
        message: String,
    },
    /// A requested tag/commit/object was not found.
    NotFound {
        /// What the crate was trying to do.
        context: &'static str,
        /// Missing target.
        target: String,
    },
    /// File-system or process I/O failure.
    Io {
        /// What the crate was trying to do.
        context: &'static str,
        /// Path involved, when known.
        path: Option<PathBuf>,
        /// Underlying error description.
        message: String,
    },
    /// Output from a signing tool or git could not be parsed.
    Parse {
        /// What the crate was trying to parse.
        context: &'static str,
        /// Parse failure details.
        message: String,
    },
}

impl fmt::Display for SigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolNotFound { program, context } => write!(
                f,
                "{context}: required signing tool `{program}` was not found; install it or configure the program path"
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
            Self::InvalidInput { context, message } => {
                write!(f, "{context}: invalid input: {message}")
            }
            Self::InvalidConfigValue {
                key,
                value,
                message,
            } => {
                write!(
                    f,
                    "invalid value for git config `{key}` = {value:?}: {message}"
                )
            }
            Self::NotFound { context, target } => {
                write!(f, "{context}: target `{target}` was not found")
            }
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

impl std::error::Error for SigningError {}
