//! 错误模型：监听层只有四类失败——notify 后端错误、本地 IO 错误、配置
//! 错误、线程创建失败。运行期（worker 线程内）的单条事件错误不外抛：
//! notify 后端偶发错误被丢弃并继续监听（防抖窗口保证不丢批）。

use std::fmt;
use std::io;
use std::path::PathBuf;

/// 监听层错误。
#[derive(Debug)]
pub enum WatchError {
    /// notify 后端（inotify/ReadDirectoryChangesW/FSEvents…）初始化或
    /// 注册监听失败。
    Notify(notify::Error),
    /// 打开仓库路径（canonicalize 等）失败。
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// 配置越界（防抖窗口须在 500–1000ms、路径集上限 > 0 等）。
    Config(String),
    /// worker 线程创建失败。
    Thread(std::io::Error),
}

impl fmt::Display for WatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Notify(e) => write!(f, "notify backend error: {e}"),
            Self::Io { path, source } => write!(f, "io error on {}: {source}", path.display()),
            Self::Config(msg) => write!(f, "invalid watch config: {msg}"),
            Self::Thread(source) => write!(f, "failed to spawn watcher thread: {source}"),
        }
    }
}

impl std::error::Error for WatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Notify(e) => Some(e),
            Self::Io { source, .. } => Some(source),
            Self::Config(_) => None,
            Self::Thread(source) => Some(source),
        }
    }
}

impl From<notify::Error> for WatchError {
    fn from(e: notify::Error) -> Self {
        Self::Notify(e)
    }
}

/// 监听层 Result 别名。
pub type WatchResult<T> = Result<T, WatchError>;
