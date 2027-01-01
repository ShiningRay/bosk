//! 监听配置：防抖窗口（500–1000ms，默认 800ms，issue #13）、路径集上限、
//! 剪枝目录（默认清单承 docs/plan.md §10.2 扫描剪枝规则）。

use std::time::Duration;

use crate::error::{WatchError, WatchResult};

/// 防抖窗口下限（issue #13：可配 500–1000ms）。
pub const MIN_DEBOUNCE: Duration = Duration::from_millis(500);
/// 防抖窗口上限。
pub const MAX_DEBOUNCE: Duration = Duration::from_millis(1000);
/// 默认窗口（issue #13：默认 800ms）。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(800);
/// 默认单批 worktree 路径集上限（超出置 `truncated`，消费者按全量刷新处理）。
pub const DEFAULT_MAX_PATHS: usize = 4096;
/// 默认剪枝目录（plan §10.2：构建/依赖噪音目录）。
pub const DEFAULT_PRUNE_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "build",
    "dist",
    ".cache",
    "vendor",
];

/// 监听配置。
#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// 防抖窗口宽度，须在 [`MIN_DEBOUNCE`]–[`MAX_DEBOUNCE`] 闭区间内。
    pub debounce: Duration,
    /// 单个 [`ChangeBatch`](crate::ChangeBatch) 最多保留的 worktree 相对路径
    /// 数；超出后置 `truncated` 并丢弃新增路径。
    pub max_paths: usize,
    /// 剪枝目录名：worktree 事件路径中任一路径分量命中即按噪音丢弃。
    pub prune_dirs: Vec<String>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            max_paths: DEFAULT_MAX_PATHS,
            prune_dirs: DEFAULT_PRUNE_DIRS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl WatchConfig {
    /// 校验配置；越界即报错（不静默钳制，避免配置错误被掩盖）。
    pub fn validate(&self) -> WatchResult<()> {
        if self.debounce < MIN_DEBOUNCE || self.debounce > MAX_DEBOUNCE {
            return Err(WatchError::Config(format!(
                "debounce {:?} outside allowed range {:?}..={:?}",
                self.debounce, MIN_DEBOUNCE, MAX_DEBOUNCE
            )));
        }
        if self.max_paths == 0 {
            return Err(WatchError::Config("max_paths must be > 0".into()));
        }
        if self.prune_dirs.iter().any(|d| d.is_empty()) {
            return Err(WatchError::Config("prune_dirs contains empty name".into()));
        }
        Ok(())
    }
}
