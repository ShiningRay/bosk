//! 扫描/缓存/复核错误类型（std::error::Error，无额外错误库依赖）。

use std::fmt;
use std::io;
use std::path::PathBuf;

pub type ScanResult<T> = Result<T, ScanError>;

#[derive(Debug)]
pub enum ScanError {
    RootNotFound(PathBuf),
    RootNotDirectory(PathBuf),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    CacheIo {
        path: PathBuf,
        source: io::Error,
    },
    CacheParse {
        path: PathBuf,
        source: serde_json::Error,
    },
    CacheSerialize(serde_json::Error),
    UnsupportedCacheVersion {
        found: u32,
        expected: u32,
    },
    GitVerify {
        path: PathBuf,
        message: String,
    },
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotFound(p) => write!(f, "scan root does not exist: {}", p.display()),
            Self::RootNotDirectory(p) => write!(f, "scan root is not a directory: {}", p.display()),
            Self::Io { path, source } => write!(f, "i/o error at {}: {source}", path.display()),
            Self::CacheIo { path, source } => {
                write!(f, "cache i/o error at {}: {source}", path.display())
            }
            Self::CacheParse { path, source } => {
                write!(f, "invalid scan cache at {}: {source}", path.display())
            }
            Self::CacheSerialize(e) => write!(f, "failed to serialize scan cache: {e}"),
            Self::UnsupportedCacheVersion { found, expected } => write!(
                f,
                "unsupported scan cache version {found} (expected {expected})"
            ),
            Self::GitVerify { path, message } => {
                write!(
                    f,
                    "git toplevel verification failed at {}: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::CacheIo { source, .. } => Some(source),
            Self::CacheParse { source, .. } => Some(source),
            Self::CacheSerialize(source) => Some(source),
            _ => None,
        }
    }
}
