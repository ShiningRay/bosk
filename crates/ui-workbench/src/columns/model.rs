//! 分列式多仓库展示（issue #50 / docs/plan.md §10.1）的纯数据模型：
//! - 列集合（仓库路径 + 列宽 + 折叠态 + 顺序 + 焦点 + Project 名）；
//! - 焦点分层（[`ColumnTier`]）：焦点列 / 可见列 / 隐藏列（折叠或超出
//!   可见上限 6 列）；
//! - Project 快照（仓库集合 + 每列 repo_path + 列宽与顺序 + 焦点）；
//! - 加载轨迹/计数（[`ColumnLoadStats`]）：用于断言非焦点列绝不发起
//!   提交历史流与 Diff 请求。
//!
//! 本模块无 GPUI 依赖，便于确定性单测与性能验证。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::repo_list::model::normalize_absolute_path;
pub use crate::repo_list::model::path_key;

/// 可见列上限（硬性性能预算，docs/plan.md §10.1）。
pub const MAX_VISIBLE_COLUMNS: usize = 6;
/// 默认列宽（逻辑像素）。
pub const DEFAULT_COLUMN_WIDTH: f32 = 320.0;
/// 列宽下限 / 上限（拖拽夹取）。
pub const MIN_COLUMN_WIDTH: f32 = 180.0;
pub const MAX_COLUMN_WIDTH: f32 = 1600.0;
/// 列间 resize handle 宽度（逻辑像素）。
pub const COLUMN_RESIZE_HANDLE_WIDTH: f32 = 6.0;
/// 可见列慢轮询最小间隔（硬性：≥2s，防抖合并）。
pub const VISIBLE_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 默认 Project 名。
pub const DEFAULT_PROJECT_NAME: &str = "default";

/// 列的可见性/调度分层（watcher 三档降频的依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnTier {
    /// 焦点列：watcher 实时事件，按需加载历史与 Diff。
    Focused,
    /// 可见非焦点列：仅轻量状态慢轮询（≥2s 防抖合并）。
    Visible,
    /// 隐藏列（折叠或超出可见上限）：按需，切回时刷新一次。
    Hidden,
}

impl ColumnTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Focused => "focused",
            Self::Visible => "visible",
            Self::Hidden => "hidden",
        }
    }
}

/// 持久化的 Project 列条目（`projects.json` 的 schema 元素）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectColumn {
    pub repo_path: String,
    #[serde(default = "default_column_width")]
    pub width: f32,
    #[serde(default)]
    pub collapsed: bool,
}

fn default_column_width() -> f32 {
    DEFAULT_COLUMN_WIDTH
}

/// 一个保存的 Project：仓库集合 + 每列 repo_path + 列宽与顺序 + 焦点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnProject {
    pub name: String,
    #[serde(default)]
    pub columns: Vec<ProjectColumn>,
    #[serde(default)]
    pub focused: Option<usize>,
}

impl ColumnProject {
    pub fn new(
        name: impl Into<String>,
        columns: Vec<ProjectColumn>,
        focused: Option<usize>,
    ) -> Self {
        Self {
            name: name.into(),
            columns,
            focused,
        }
    }

    pub fn repo_paths(&self) -> Vec<PathBuf> {
        self.columns
            .iter()
            .map(|column| PathBuf::from(&column.repo_path))
            .collect()
    }
}

/// 运行时列条目。
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnEntry {
    pub path: PathBuf,
    pub width: f32,
    pub collapsed: bool,
}

impl ColumnEntry {
    pub fn new(path: PathBuf, width: f32, collapsed: bool) -> Self {
        Self {
            path,
            width: clamp_width(width),
            collapsed,
        }
    }
}

/// 列宽夹取到 [`MIN_COLUMN_WIDTH`, `MAX_COLUMN_WIDTH`]；NaN 回退默认宽度。
pub fn clamp_width(width: f32) -> f32 {
    if !width.is_finite() {
        return DEFAULT_COLUMN_WIDTH;
    }
    width.clamp(MIN_COLUMN_WIDTH, MAX_COLUMN_WIDTH)
}

/// `add_column` 结果（已存在的同路径列去重）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddColumnResult {
    Added(usize),
    Existing(usize),
}

/// 分列布局模型（纯数据、可序列化到 Project）。
#[derive(Debug, Clone)]
pub struct ColumnModel {
    columns: Vec<ColumnEntry>,
    focused: Option<usize>,
    max_visible: usize,
    project_name: String,
}

impl Default for ColumnModel {
    fn default() -> Self {
        Self::new()
    }
}

impl ColumnModel {
    pub fn new() -> Self {
        Self {
            columns: Vec::new(),
            focused: None,
            max_visible: MAX_VISIBLE_COLUMNS,
            project_name: DEFAULT_PROJECT_NAME.to_string(),
        }
    }

    pub fn with_limit(max_visible: usize) -> Self {
        let mut model = Self::new();
        model.max_visible = max_visible.max(1);
        model
    }

    /// 从 Project 快照恢复（路径规范化 + 去重 + 焦点合法性修正）。
    pub fn from_project(project: &ColumnProject) -> Self {
        let mut model = Self::new();
        model.apply_project(project);
        model
    }

    pub fn apply_project(&mut self, project: &ColumnProject) {
        self.columns.clear();
        for column in &project.columns {
            let path = normalize_absolute_path(Path::new(&column.repo_path));
            if self.index_of_path(&path).is_some() {
                continue;
            }
            self.columns.push(ColumnEntry::new(
                path,
                clamp_width(column.width),
                column.collapsed,
            ));
        }
        self.project_name = if project.name.trim().is_empty() {
            DEFAULT_PROJECT_NAME.to_string()
        } else {
            project.name.clone()
        };
        self.focused = project.focused;
        self.normalize_focus();
    }

    pub fn to_project(&self) -> ColumnProject {
        ColumnProject {
            name: self.project_name.clone(),
            columns: self
                .columns
                .iter()
                .map(|entry| ProjectColumn {
                    repo_path: entry.path.to_string_lossy().into_owned(),
                    width: entry.width,
                    collapsed: entry.collapsed,
                })
                .collect(),
            focused: self.focused,
        }
    }

    pub fn max_visible(&self) -> usize {
        self.max_visible
    }

    pub fn set_max_visible(&mut self, max_visible: usize) {
        self.max_visible = max_visible.max(1);
        self.normalize_focus();
    }

    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    pub fn set_project_name(&mut self, name: impl Into<String>) {
        let name = name.into();
        self.project_name = if name.trim().is_empty() {
            DEFAULT_PROJECT_NAME.to_string()
        } else {
            name
        };
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    pub fn entries(&self) -> &[ColumnEntry] {
        &self.columns
    }

    pub fn entry(&self, ix: usize) -> Option<&ColumnEntry> {
        self.columns.get(ix)
    }

    pub fn path_at(&self, ix: usize) -> Option<&Path> {
        self.columns.get(ix).map(|entry| entry.path.as_path())
    }

    pub fn index_of_path(&self, path: &Path) -> Option<usize> {
        let key = path_key(path);
        self.columns
            .iter()
            .position(|entry| path_key(&entry.path) == key)
    }

    pub fn contains_path(&self, path: &Path) -> bool {
        self.index_of_path(path).is_some()
    }

    /// 当前可见列（未折叠且在上限内），按列顺序。
    pub fn visible_indices(&self) -> Vec<usize> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.collapsed)
            .map(|(ix, _)| ix)
            .take(self.max_visible.max(1))
            .collect()
    }

    /// 折叠列（隐藏）。
    pub fn collapsed_indices(&self) -> Vec<usize> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.collapsed)
            .map(|(ix, _)| ix)
            .collect()
    }

    /// 未折叠但因超过可见上限（6 列）而隐藏的列。
    pub fn overflow_indices(&self) -> Vec<usize> {
        let visible = self.visible_indices();
        self.columns
            .iter()
            .enumerate()
            .filter(|(ix, entry)| !entry.collapsed && !visible.contains(ix))
            .map(|(ix, _)| ix)
            .collect()
    }

    /// 全部隐藏列（折叠 + 超限），按列顺序。
    pub fn hidden_indices(&self) -> Vec<usize> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(ix, entry)| entry.collapsed || !self.visible_indices().contains(ix))
            .map(|(ix, _)| ix)
            .collect()
    }

    pub fn visible_len(&self) -> usize {
        self.visible_indices().len()
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.focused
    }

    pub fn focused_entry(&self) -> Option<&ColumnEntry> {
        self.focused.and_then(|ix| self.columns.get(ix))
    }

    pub fn focused_path(&self) -> Option<&Path> {
        self.focused_entry().map(|entry| entry.path.as_path())
    }

    /// 列的分层：焦点列 / 可见列 / 隐藏列。焦点永远只落在可见列上。
    pub fn tier(&self, ix: usize) -> ColumnTier {
        if ix >= self.columns.len() {
            return ColumnTier::Hidden;
        }
        let visible = self.visible_indices();
        if !visible.contains(&ix) {
            return ColumnTier::Hidden;
        }
        if self.focused == Some(ix) {
            ColumnTier::Focused
        } else {
            ColumnTier::Visible
        }
    }

    /// 聚焦第 `ix` 列。若该列已折叠则恢复；若因超出可见上限被隐藏则将其
    /// 移入可见窗口（与最后一个可见槽位交换顺序）。返回新的列下标。
    pub fn focus(&mut self, ix: usize) -> Option<usize> {
        if ix >= self.columns.len() {
            return None;
        }
        if self.columns[ix].collapsed {
            self.columns[ix].collapsed = false;
        }
        let visible = self.visible_indices();
        let mut target = ix;
        if !visible.contains(&target) {
            let last_visible = *visible.last().unwrap_or(&0);
            let entry = self.columns.remove(target);
            let insert_at = last_visible.min(self.columns.len());
            self.columns.insert(insert_at, entry);
            target = insert_at;
        }
        self.focused = Some(target);
        Some(target)
    }

    pub fn clear_focus(&mut self) {
        self.focused = None;
    }

    /// 折叠为标签（隐藏）。焦点列被折叠时焦点移到下一可见列（无则上一列）。
    pub fn collapse(&mut self, ix: usize) -> bool {
        let Some(entry) = self.columns.get_mut(ix) else {
            return false;
        };
        if entry.collapsed {
            return false;
        }
        entry.collapsed = true;
        if self.focused == Some(ix) {
            let visible = self.visible_indices();
            self.focused = visible
                .iter()
                .copied()
                .find(|&candidate| candidate > ix)
                .or_else(|| visible.last().copied());
        }
        true
    }

    /// 从折叠/隐藏恢复为可见列。若 6 个可见槽位已满，则通过聚焦把该列
    /// 换入可见窗口（保持可见上限硬约束）。
    pub fn restore(&mut self, ix: usize) -> bool {
        let Some(entry) = self.columns.get_mut(ix) else {
            return false;
        };
        if !entry.collapsed {
            return false;
        }
        entry.collapsed = false;
        let visible = self.visible_indices();
        if !visible.contains(&ix) {
            let _ = self.focus(ix);
        } else if self.focused.is_none() {
            self.focused = Some(ix);
        }
        true
    }

    pub fn toggle_collapse(&mut self, ix: usize) -> bool {
        match self.columns.get(ix) {
            Some(entry) if entry.collapsed => self.restore(ix),
            Some(_) => self.collapse(ix),
            None => false,
        }
    }

    /// 加入一列（同路径去重）。默认不改变焦点。
    pub fn add_column(&mut self, path: impl AsRef<Path>, width: Option<f32>) -> AddColumnResult {
        let path = normalize_absolute_path(path.as_ref());
        if let Some(ix) = self.index_of_path(&path) {
            return AddColumnResult::Existing(ix);
        }
        let width = clamp_width(width.unwrap_or(DEFAULT_COLUMN_WIDTH));
        self.columns.push(ColumnEntry::new(path, width, false));
        AddColumnResult::Added(self.columns.len() - 1)
    }

    /// 追加一列并聚焦（「打开为分列」语义）。返回最终列下标。
    pub fn add_and_focus(&mut self, path: impl AsRef<Path>, width: Option<f32>) -> usize {
        let ix = match self.add_column(path, width) {
            AddColumnResult::Added(ix) | AddColumnResult::Existing(ix) => ix,
        };
        self.focus(ix).unwrap_or(ix)
    }

    pub fn remove_column(&mut self, ix: usize) -> Option<ColumnEntry> {
        if ix >= self.columns.len() {
            return None;
        }
        let removed = self.columns.remove(ix);
        match self.focused {
            Some(focus) if focus == ix => {
                let visible = self.visible_indices();
                self.focused = visible
                    .iter()
                    .copied()
                    .find(|&candidate| candidate >= ix)
                    .or_else(|| visible.last().copied());
            }
            Some(focus) if focus > ix => self.focused = Some(focus - 1),
            _ => {}
        }
        Some(removed)
    }

    /// 调整列宽（夹取到上下限），返回新宽度。
    pub fn resize_column(&mut self, ix: usize, width: f32) -> Option<f32> {
        let entry = self.columns.get_mut(ix)?;
        entry.width = clamp_width(width);
        Some(entry.width)
    }

    /// 调整顺序（`from` 移到 `to`），同步修正焦点下标。
    pub fn move_column(&mut self, from: usize, to: usize) -> bool {
        if from >= self.columns.len() || to >= self.columns.len() || from == to {
            return false;
        }
        let focus_path = self.focused_path().map(Path::to_path_buf);
        let entry = self.columns.remove(from);
        self.columns.insert(to, entry);
        if let Some(path) = focus_path {
            self.focused = self.index_of_path(&path);
        }
        self.normalize_focus();
        true
    }

    fn normalize_focus(&mut self) {
        if self.columns.is_empty() {
            self.focused = None;
            return;
        }
        let visible = self.visible_indices();
        match self.focused {
            Some(ix) if visible.contains(&ix) => {}
            Some(ix) if ix < self.columns.len() && !self.columns[ix].collapsed => {
                // 焦点落在超限隐藏列：尝试移入可见窗口。
                let _ = self.focus(ix);
            }
            _ => {
                self.focused = visible.first().copied();
            }
        }
    }
}

/// 加载类别（用于证据断言：非焦点列不得出现 HistoryStart / DiffCreated）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnLoadKind {
    /// 轻量状态行读取（git-engine status / refs，无历史与 Diff）。
    Status,
    /// 启动提交历史流（Commit Graph）。
    HistoryStart,
    /// 创建 Diff 桥 / Diff 视图（Diff 请求前置）。
    DiffCreated,
    /// 焦点切换丢弃旧列运行时（取消旧任务）。
    RuntimeCancel,
    /// 焦点列 watcher 启动 / 停止。
    WatcherStart,
    WatcherStop,
    /// 可见列慢轮询触发。
    VisiblePoll,
    /// 隐藏列切回时的一次性刷新。
    ShownOnDemand,
    /// 隐藏列上的刷新请求被延后（不立即加载）。
    HiddenDeferred,
}

impl ColumnLoadKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::HistoryStart => "history-start",
            Self::DiffCreated => "diff-created",
            Self::RuntimeCancel => "runtime-cancel",
            Self::WatcherStart => "watcher-start",
            Self::WatcherStop => "watcher-stop",
            Self::VisiblePoll => "visible-poll",
            Self::ShownOnDemand => "shown-on-demand",
            Self::HiddenDeferred => "hidden-deferred",
        }
    }
}

/// 单条加载轨迹事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnLoadEvent {
    pub path: PathBuf,
    pub kind: ColumnLoadKind,
}

/// 加载轨迹/计数（Arc<Mutex<..>> 共享给 columns 视图；测试断言用）。
#[derive(Debug, Clone, Default)]
pub struct ColumnLoadStats {
    events: Vec<ColumnLoadEvent>,
    status_loads: HashMap<String, u64>,
    history_loads: HashMap<String, u64>,
    diff_loads: HashMap<String, u64>,
    cancels: HashMap<String, u64>,
}

impl ColumnLoadStats {
    pub fn record(&mut self, path: &Path, kind: ColumnLoadKind) {
        let key = path_key(path);
        match kind {
            ColumnLoadKind::Status => *self.status_loads.entry(key).or_default() += 1,
            ColumnLoadKind::HistoryStart => *self.history_loads.entry(key).or_default() += 1,
            ColumnLoadKind::DiffCreated => *self.diff_loads.entry(key).or_default() += 1,
            ColumnLoadKind::RuntimeCancel => *self.cancels.entry(key).or_default() += 1,
            _ => {}
        }
        self.events.push(ColumnLoadEvent {
            path: path.to_path_buf(),
            kind,
        });
    }

    pub fn events(&self) -> &[ColumnLoadEvent] {
        &self.events
    }

    pub fn event_count(&self, path: &Path, kind: ColumnLoadKind) -> u64 {
        self.events
            .iter()
            .filter(|event| event.kind == kind && path_key(&event.path) == path_key(path))
            .count() as u64
    }

    pub fn status_loads(&self, path: &Path) -> u64 {
        self.status_loads.get(&path_key(path)).copied().unwrap_or(0)
    }

    pub fn history_loads(&self, path: &Path) -> u64 {
        self.history_loads
            .get(&path_key(path))
            .copied()
            .unwrap_or(0)
    }

    pub fn diff_loads(&self, path: &Path) -> u64 {
        self.diff_loads.get(&path_key(path)).copied().unwrap_or(0)
    }

    pub fn cancel_count(&self, path: &Path) -> u64 {
        self.cancels.get(&path_key(path)).copied().unwrap_or(0)
    }

    /// 某仓库是否出现过任何重加载（历史 / Diff）。
    pub fn has_heavy_activity(&self, path: &Path) -> bool {
        self.history_loads(path) > 0 || self.diff_loads(path) > 0
    }

    pub fn total_heavy_events(&self) -> u64 {
        self.history_loads.values().sum::<u64>() + self.diff_loads.values().sum::<u64>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bosk-column-model-{name}"))
    }

    #[test]
    fn visible_cap_is_six_and_hides_overflow() {
        let mut model = ColumnModel::new();
        assert_eq!(
            model.max_visible(),
            MAX_VISIBLE_COLUMNS,
            "可见列上限硬性为 6"
        );
        for ix in 0..8 {
            model.add_column(path(&format!("repo-{ix}")), Some(300.0));
        }
        assert_eq!(model.len(), 8);
        assert_eq!(model.visible_indices(), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(model.overflow_indices(), vec![6, 7]);
        assert_eq!(model.tier(0), ColumnTier::Visible);
        assert_eq!(model.tier(6), ColumnTier::Hidden);
        // 聚焦超限列会把它换入可见窗口。
        let new_ix = model.focus(6).expect("promote overflow column");
        assert_eq!(new_ix, 5);
        assert!(model.visible_indices().contains(&new_ix));
        assert_eq!(model.tier(new_ix), ColumnTier::Focused);
        assert_eq!(model.visible_indices().len(), 6);
    }

    #[test]
    fn collapse_and_restore_update_focus_and_tiers() {
        let mut model = ColumnModel::new();
        let a = model.add_and_focus(path("a"), Some(400.0));
        let b = model.add_column(path("b"), Some(300.0));
        let b = match b {
            AddColumnResult::Added(ix) => ix,
            AddColumnResult::Existing(ix) => ix,
        };
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(model.tier(0), ColumnTier::Focused);
        assert_eq!(model.tier(1), ColumnTier::Visible);

        // 折叠焦点列：焦点移到下一可见列 b；被折叠列降为 Hidden。
        assert!(model.collapse(0));
        assert_eq!(model.tier(0), ColumnTier::Hidden);
        assert_eq!(model.focused_index(), Some(1));
        assert_eq!(model.tier(1), ColumnTier::Focused);
        assert_eq!(model.collapsed_indices(), vec![0]);

        // 恢复折叠列：可见但不抢焦点（b 仍焦点）。
        assert!(model.restore(0));
        assert_eq!(model.tier(0), ColumnTier::Visible);
        assert_eq!(model.tier(1), ColumnTier::Focused);
        assert!(model.collapsed_indices().is_empty());

        // 折叠非焦点列不影响焦点。
        assert!(model.collapse(0));
        assert_eq!(model.focused_index(), Some(1));
        assert!(!model.collapse(0), "重复折叠幂等");
    }

    #[test]
    fn restore_when_visible_cap_full_promotes_column_into_view() {
        let mut model = ColumnModel::new();
        for ix in 0..6 {
            model.add_column(path(&format!("full-{ix}")), Some(220.0));
        }
        let hidden_ix = match model.add_column(path("seventh"), Some(220.0)) {
            AddColumnResult::Added(ix) => ix,
            AddColumnResult::Existing(ix) => ix,
        };
        model.collapse(hidden_ix);
        assert_eq!(model.tier(hidden_ix), ColumnTier::Hidden);
        let old_focus = model.focus(0).unwrap();
        assert_eq!(old_focus, 0);

        // 恢复第 7 列时 6 个槽位已满：换入可见窗口并成为焦点。
        assert!(model.restore(hidden_ix));
        assert_eq!(model.visible_len(), 6);
        assert_eq!(
            model.tier(model.focused_index().unwrap()),
            ColumnTier::Focused
        );
        assert!(
            model
                .visible_indices()
                .contains(&model.focused_index().unwrap())
        );
        assert!(model.overflow_indices().len() == 1);
    }

    #[test]
    fn width_resize_clamps_and_updates_model() {
        let mut model = ColumnModel::new();
        let ix = model.add_and_focus(path("resize"), Some(300.0));
        assert_eq!(model.entry(ix).unwrap().width, 300.0);
        assert_eq!(model.resize_column(ix, 420.0), Some(420.0));
        assert_eq!(model.entry(ix).unwrap().width, 420.0);
        assert_eq!(model.resize_column(ix, 10.0), Some(MIN_COLUMN_WIDTH));
        assert_eq!(model.resize_column(ix, 99_000.0), Some(MAX_COLUMN_WIDTH));
        assert_eq!(model.resize_column(9, 300.0), None);
    }

    #[test]
    fn add_column_dedups_by_path_key() {
        let mut model = ColumnModel::new();
        let first = model.add_column(path("dup"), Some(250.0));
        let second = model.add_column(path("dup"), Some(999.0));
        assert_eq!(first, AddColumnResult::Added(0));
        assert_eq!(second, AddColumnResult::Existing(0));
        assert_eq!(model.len(), 1);
        assert_eq!(model.entry(0).unwrap().width, 250.0);
    }

    #[test]
    fn remove_column_keeps_focus_on_visible_sibling() {
        let mut model = ColumnModel::new();
        model.add_column(path("r0"), Some(200.0));
        model.add_column(path("r1"), Some(200.0));
        model.add_column(path("r2"), Some(200.0));
        model.focus(1);
        let removed = model.remove_column(1).expect("removed");
        assert_eq!(removed.path, normalize_absolute_path(&path("r1")));
        assert_eq!(model.len(), 2);
        let focus = model.focused_index().expect("focus kept");
        assert_eq!(model.path_at(focus), Some(path("r2").as_path()));
        assert_eq!(model.tier(focus), ColumnTier::Focused);
    }

    #[test]
    fn project_snapshot_preserves_repo_set_paths_widths_order_and_name() {
        let mut model = ColumnModel::new();
        model.set_project_name("release-1.0");
        model.add_column(path("p0"), Some(410.0));
        model.add_column(path("p1"), Some(260.0));
        model.add_column(path("p2"), Some(305.0));
        model.collapse(1);
        model.focus(2);
        let project = model.to_project();
        assert_eq!(project.name, "release-1.0");
        assert_eq!(project.columns.len(), 3);
        assert_eq!(project.focused, Some(2));

        let restored = ColumnModel::from_project(&project);
        assert_eq!(restored.project_name(), "release-1.0");
        assert_eq!(restored.len(), 3);
        assert_eq!(restored.entry(0).unwrap().width, 410.0);
        assert_eq!(restored.entry(1).unwrap().width, 260.0);
        assert!(restored.entry(1).unwrap().collapsed);
        assert_eq!(restored.entry(2).unwrap().width, 305.0);
        assert_eq!(restored.focused_index(), Some(2));
        assert_eq!(
            restored
                .entries()
                .iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>(),
            vec![
                normalize_absolute_path(&path("p0")),
                normalize_absolute_path(&path("p1")),
                normalize_absolute_path(&path("p2")),
            ]
        );
        assert_eq!(restored.to_project(), project);
    }

    #[test]
    fn load_stats_track_light_vs_heavy_per_repo() {
        let mut stats = ColumnLoadStats::default();
        let a = path("stats-a");
        let b = path("stats-b");
        stats.record(&a, ColumnLoadKind::Status);
        stats.record(&b, ColumnLoadKind::Status);
        stats.record(&b, ColumnLoadKind::Status);
        stats.record(&a, ColumnLoadKind::HistoryStart);
        stats.record(&a, ColumnLoadKind::DiffCreated);
        stats.record(&a, ColumnLoadKind::RuntimeCancel);

        assert_eq!(stats.status_loads(&a), 1);
        assert_eq!(stats.status_loads(&b), 2);
        assert_eq!(stats.history_loads(&a), 1);
        assert_eq!(stats.history_loads(&b), 0);
        assert_eq!(stats.diff_loads(&a), 1);
        assert_eq!(stats.diff_loads(&b), 0);
        assert_eq!(stats.cancel_count(&a), 1);
        assert!(stats.has_heavy_activity(&a));
        assert!(!stats.has_heavy_activity(&b));
        assert_eq!(stats.total_heavy_events(), 2);
    }
}
