//! 扫描配置与默认值（docs/plan.md §10.2）。

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 默认剪枝目录（与 crates/watcher 的噪音目录清单一致）。
pub const DEFAULT_PRUNE_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    ".cache",
    "vendor",
];

/// 根目录 watcher 增量重扫的默认防抖窗口：2s（§10.2）。
pub const DEFAULT_RESCAN_DEBOUNCE: Duration = Duration::from_secs(2);

/// 默认并行度：机器逻辑核数，钳制在 1..=8（避免超小/超大机器上线程过多）。
pub fn default_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
}

fn default_prune_dirs() -> Vec<String> {
    DEFAULT_PRUNE_DIRS
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanConfig {
    /// 按目录名精确匹配的剪枝清单（默认 `node_modules`/`target`/`build`/
    /// `dist`/`.cache`/`vendor`）。
    #[serde(default = "default_prune_dirs")]
    pub prune_dirs: Vec<String>,
    /// 用户自定义剪枝 glob（不含 `/` 匹配目录名，含 `/` 匹配相对扫描根路径）。
    #[serde(default)]
    pub custom_prune_globs: Vec<String>,
    /// 最大考察目录深度（扫描根为 0）；`None` 表示不限（默认，靠剪枝控制）。
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// 是否把 bare 仓库纳入结果；默认 `false`（排除）。
    #[serde(default)]
    pub include_bare: bool,
    /// 并行遍历线程数；0 视同 1。
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            prune_dirs: default_prune_dirs(),
            custom_prune_globs: Vec::new(),
            max_depth: None,
            include_bare: false,
            concurrency: default_concurrency(),
        }
    }
}

impl ScanConfig {
    pub fn effective_concurrency(&self) -> usize {
        self.concurrency.max(1)
    }
}
