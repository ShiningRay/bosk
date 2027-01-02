//! 文件历史视图（issue #117 / #36 UI 部分）：底 dock
//! [`crate::panels::FileHistoryPanel`] 的真实内容实现。
//!
//! # 数据流（0 主线程 IO）
//!
//! [`FileHistoryView::set_file`] 在后台线程调用
//! `file_history::file_history_cancellable`（`git log --follow --name-status -M`，
//! 默认 `follow = true` 跨 rename 追踪；argv 数组、只读、可取消），结果写入
//! 槽位由面板泵取回。快速切换文件时旧 [`CancelToken`] 先取消、旧代数结果
//! 被丢弃。
//!
//! # 语义
//!
//! - 每条提交展示短 oid、作者、时间、subject、状态（Added / Modified /
//!   Renamed / Deleted / …）；rename / copy 展示 `old_path → new_path`。
//! - 关闭 follow 时显式提示「历史截止于 rename（follow=false）」。
//! - **与 Diff 联动**：点击条目 → 解析首父后把 commit + 目标文件发布到
//!   [`crate::diff_view::SelectionHub`]（`publish_file`），并选中 Diff 标签；
//!   Diff 面板加载该 commit 并定位到该文件。同时请求 Commit Graph 选中/滚动。
//! - 条目右侧「Blame」按钮 → 以该 commit 的 revision 打开 Blame 视图。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use file_history::{
    CancelToken, FileChangeStatus, FileCommit, FileHistoryOptions, FileHistoryResult,
    file_history_cancellable,
};
use gpui_kit::AppContext as _;
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};

use crate::blame_view::{is_zero_oid, short_oid};
use crate::commit_graph::{CommitGraphSession, format_commit_time};
use crate::diff_view::DiffBridge;
use crate::panels::FileHistoryPanel;
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// 文件历史行高（逻辑像素，固定）。
pub const FILE_HISTORY_ROW_HEIGHT: f32 = 24.0;
/// 加载态泵轮询间隔。
pub const FILE_HISTORY_POLL_LOADING: Duration = Duration::from_millis(16);
/// 空闲态泵轮询间隔。
pub const FILE_HISTORY_POLL_IDLE: Duration = Duration::from_millis(120);
/// 关闭 follow 时的语义提示文案（测试锚定）。
pub const FOLLOW_OFF_NOTICE: &str = "历史截止于 rename（follow=false）";

/// 文件历史加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileHistoryLoadState {
    /// 尚未选择文件。
    Idle,
    /// 后台 `git log` 运行中。
    Loading,
    /// 已就绪。
    Ready,
    /// 失败（错误消息）。
    Error(String),
}

/// 文件变更状态的展示标签（需求指定英文状态名）。
pub fn file_status_label(status: FileChangeStatus) -> &'static str {
    match status {
        FileChangeStatus::Added => "Added",
        FileChangeStatus::Modified => "Modified",
        FileChangeStatus::Deleted => "Deleted",
        FileChangeStatus::Renamed => "Renamed",
        FileChangeStatus::Copied => "Copied",
        FileChangeStatus::TypeChanged => "TypeChanged",
        FileChangeStatus::Unmerged => "Unmerged",
        FileChangeStatus::Unknown => "Unknown",
    }
}

fn file_status_color(status: FileChangeStatus) -> gpui_kit::Hsla {
    let color = match status {
        FileChangeStatus::Added => 0x2fbf71,
        FileChangeStatus::Modified => 0x8ab4f8,
        FileChangeStatus::Deleted => 0xef6e5e,
        FileChangeStatus::Renamed | FileChangeStatus::Copied => 0xe5b445,
        FileChangeStatus::TypeChanged => 0xb48ead,
        FileChangeStatus::Unmerged => 0xef6e5e,
        FileChangeStatus::Unknown => 0x9aa4b2,
    };
    rgb(color).into()
}

/// rename / copy 的 `old → new` 标注（否则 None）。
pub fn rename_annotation(commit: &FileCommit) -> Option<String> {
    match (&commit.old_path, &commit.new_path) {
        (Some(old), Some(new)) if old != new => Some(format!("{old} → {new}")),
        (Some(old), None) => Some(format!("{old} → (deleted)")),
        _ => None,
    }
}

/// 单条历史记录的完整 hover 摘要。
pub fn history_commit_tooltip(commit: &FileCommit) -> String {
    let mut text = format!(
        "{}\ncommit {}\n作者：{} · {}\n状态：{}",
        commit.subject,
        commit.oid,
        commit.author,
        format_commit_time(commit.author_time),
        file_status_label(commit.status),
    );
    if let Some(paths) = rename_annotation(commit) {
        text.push_str(&format!("\n路径：{paths}"));
    }
    text
}

struct FileHistoryTooltipView {
    text: String,
}

impl Render for FileHistoryTooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = v_flex()
            .max_w(px(520.0))
            .p_2()
            .gap_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(0x30363d))
            .bg(rgb(0x0d1117))
            .text_size(px(11.0))
            .text_color(rgb(0xdde6f0));
        for (ix, line) in self.text.split('\n').enumerate() {
            let color = if ix == 0 {
                rgb(0xffffff)
            } else {
                rgb(0x9aa4b2)
            };
            col = col.child(
                div()
                    .text_color(color)
                    .child(SharedString::from(line.to_string())),
            );
        }
        col
    }
}

#[derive(Default)]
struct FileHistorySlot {
    /// 当前有效加载代数（切换目标时同步更新；旧线程不得覆写槽位）。
    active_generation: u64,
    result: Option<(u64, Result<FileHistoryResult, String>, f64)>,
}

#[derive(Default)]
struct FileHistoryShared {
    commits: Arc<Vec<FileCommit>>,
    truncated: bool,
    selected: Option<usize>,
}

/// 文件历史虚拟列表行数据源。
pub struct FileHistoryRows {
    shared: Arc<Mutex<FileHistoryShared>>,
    panel: WeakEntity<FileHistoryPanel>,
}

impl RowProvider for FileHistoryRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commits
            .len()
    }

    fn selected_row(&self) -> Option<usize> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected
    }

    fn on_selected(&mut self, row: Option<usize>) {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected = row;
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let (commit, selected) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(commit) = shared.commits.get(row).cloned() else {
                return div()
                    .h(px(FILE_HISTORY_ROW_HEIGHT))
                    .w_full()
                    .into_any_element();
            };
            (commit, shared.selected == Some(row))
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let status_color = file_status_color(commit.status);
        let status_label = file_status_label(commit.status);
        let tooltip_text = history_commit_tooltip(&commit);
        let tooltip_for_build = tooltip_text.clone();
        let rename = rename_annotation(&commit);
        let subject_text = match &rename {
            Some(annotation) => format!("{annotation} · {}", commit.subject),
            None => commit.subject.clone(),
        };
        let commit_oid = commit.oid.clone();
        let commit_short = short_oid(&commit.oid);
        let row_id = ElementId::Name(SharedString::from(format!("file-history-row-{row}")));
        let blame_id = ElementId::Name(SharedString::from(format!("file-history-row-{row}-blame")));
        let panel = self.panel.clone();
        let panel_for_blame = self.panel.clone();
        h_flex()
            .id(row_id)
            .test_support()
            .aria_label(tooltip_text)
            .h(px(FILE_HISTORY_ROW_HEIGHT))
            .w_full()
            .flex_none()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(11.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .hover(|el| el.bg(rgb(0x1b2433)))
            .tooltip(move |_window, cx| {
                cx.new(|_| FileHistoryTooltipView {
                    text: tooltip_for_build.clone(),
                })
                .into()
            })
            .on_click(move |_event, window, cx: &mut App| {
                let area = panel
                    .read_with(cx, |panel, _| panel.area.clone())
                    .ok()
                    .flatten();
                panel
                    .update(cx, |panel, cx| panel.on_row_clicked(row, cx))
                    .ok();
                if let Some(area) = area {
                    crate::panels::activate_diff_panel(Some(&area), window, cx);
                }
            })
            .child(
                div()
                    .w(px(76.0))
                    .flex_none()
                    .text_size(px(10.0))
                    .text_color(status_color)
                    .child(SharedString::from(status_label)),
            )
            .child(
                div()
                    .w(px(56.0))
                    .flex_none()
                    .text_color(rgb(0x8ab4f8))
                    .child(SharedString::from(commit_short.clone())),
            )
            .child(
                div()
                    .w(px(96.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(commit.author.clone())),
            )
            .child(
                div()
                    .w(px(118.0))
                    .flex_none()
                    .text_color(muted)
                    .child(SharedString::from(format_commit_time(commit.author_time))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(if rename.is_some() {
                        rgb(0xe5b445).into()
                    } else {
                        foreground
                    })
                    .child(SharedString::from(subject_text)),
            )
            .child(
                div()
                    .id(blame_id)
                    .test_support()
                    .aria_label(format!("Blame {commit_short}"))
                    .flex_none()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(theme.border)
                    .text_size(px(10.0))
                    .text_color(muted)
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(move |_event, window, cx: &mut App| {
                        cx.stop_propagation();
                        let target = panel_for_blame
                            .read_with(cx, |panel, _| panel.blame_target_for_row(row))
                            .ok()
                            .flatten();
                        if let Some((area, path, rev)) = target {
                            crate::panels::open_blame_panel_for_area(
                                area,
                                path,
                                Some(rev),
                                window,
                                cx,
                            );
                        }
                    })
                    .child("Blame"),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "file-history-oid-{row}"
                    ))))
                    .test_support()
                    .aria_label(commit_oid)
                    .w(px(0.0))
                    .h(px(0.0))
                    .child(""),
            )
            .into_any_element()
    }
}

/// 文件历史面板内容（由 [`FileHistoryPanel`] 持有）。
pub struct FileHistoryView {
    session: Arc<CommitGraphSession>,
    bridge: Option<Arc<DiffBridge>>,
    list: Entity<ListState<VirtualListDelegate<FileHistoryRows>>>,
    shared: Arc<Mutex<FileHistoryShared>>,
    slot: Arc<Mutex<FileHistorySlot>>,
    path: Option<String>,
    rev: Option<String>,
    follow: bool,
    state: FileHistoryLoadState,
    generation: u64,
    cancel: Option<CancelToken>,
    cancelled_tasks: usize,
    load_ms: Option<f64>,
    truncated: bool,
    status: SharedString,
    notice: Option<SharedString>,
}

impl FileHistoryView {
    /// 构建文件历史视图（由 `FileHistoryPanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        bridge: Option<Arc<DiffBridge>>,
        window: &mut Window,
        cx: &mut Context<FileHistoryPanel>,
    ) -> Self {
        let shared: Arc<Mutex<FileHistoryShared>> =
            Arc::new(Mutex::new(FileHistoryShared::default()));
        let list = virtual_list_state(
            FileHistoryRows {
                shared: Arc::clone(&shared),
                panel: cx.weak_entity(),
            },
            window,
            cx,
        );
        Self {
            session,
            bridge,
            list,
            shared,
            slot: Arc::new(Mutex::new(FileHistorySlot::default())),
            path: None,
            rev: None,
            follow: true,
            state: FileHistoryLoadState::Idle,
            generation: 0,
            cancel: None,
            cancelled_tasks: 0,
            load_ms: None,
            truncated: false,
            status: SharedString::from("请选择文件查看提交历史"),
            notice: None,
        }
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 虚拟列表实体（测试 / bench 驱动用）。
    pub fn list(&self) -> &Entity<ListState<VirtualListDelegate<FileHistoryRows>>> {
        &self.list
    }

    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub fn rev(&self) -> Option<&str> {
        self.rev.as_deref()
    }

    pub fn follow(&self) -> bool {
        self.follow
    }

    pub fn state(&self) -> &FileHistoryLoadState {
        &self.state
    }

    pub fn commits(&self) -> Arc<Vec<FileCommit>> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commits
            .clone()
    }

    pub fn commit_count(&self) -> usize {
        self.commits().len()
    }

    /// 某条历史记录对应的 `(path, rev)`（行内「Blame」按钮跳转目标）。
    pub fn blame_target_for_row(&self, row: usize) -> Option<(String, String)> {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let commit = shared.commits.get(row)?;
        let path = commit
            .new_path
            .clone()
            .or_else(|| commit.old_path.clone())
            .or_else(|| self.path.clone())?;
        Some((path, commit.oid.clone()))
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .selected
    }

    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn notice(&self) -> Option<&SharedString> {
        self.notice.as_ref()
    }

    pub fn load_ms(&self) -> Option<f64> {
        self.load_ms
    }

    pub fn cancelled_tasks(&self) -> usize {
        self.cancelled_tasks
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn cancel_token(&self) -> Option<CancelToken> {
        self.cancel.clone()
    }

    /// 设置目标文件（默认 follow rename 开）并启动后台历史查询。
    pub fn set_file(&mut self, path: impl Into<String>, cx: &mut Context<FileHistoryPanel>) {
        let path = path.into();
        let rev = self.rev.clone();
        self.load(path, rev, true, cx);
    }

    /// 显式设置目标（路径 + revision + follow）。
    pub fn set_target(
        &mut self,
        path: impl Into<String>,
        rev: Option<String>,
        follow: bool,
        cx: &mut Context<FileHistoryPanel>,
    ) {
        self.load(path.into(), rev.filter(|r| !r.is_empty()), follow, cx);
    }

    fn load(
        &mut self,
        path: String,
        rev: Option<String>,
        follow: bool,
        cx: &mut Context<FileHistoryPanel>,
    ) {
        if let Some(old) = self.cancel.take() {
            old.cancel();
            self.cancelled_tasks += 1;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let token = CancelToken::new();
        self.cancel = Some(token.clone());
        self.path = Some(path.clone());
        self.rev = rev.clone();
        self.follow = follow;
        self.state = FileHistoryLoadState::Loading;
        self.load_ms = None;
        self.truncated = false;
        self.notice = None;
        {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.commits = Arc::new(Vec::new());
            shared.truncated = false;
            shared.selected = None;
        }
        {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.active_generation = generation;
            slot.result = None;
        }
        self.status = SharedString::from(format!(
            "正在运行 git log {}：{path}{}",
            if follow {
                "--follow"
            } else {
                "（follow=false）"
            },
            rev.as_ref()
                .map(|r| format!(" @ {}", short_oid(r)))
                .unwrap_or_default()
        ));
        self.list.update(cx, |_, cx| cx.notify());

        let repo = self.session.repo_path().to_path_buf();
        let options = FileHistoryOptions {
            rev,
            follow,
            limit: None,
        };
        let slot = Arc::clone(&self.slot);
        let token_for_task = token.clone();
        let started = Instant::now();
        let spawned = std::thread::Builder::new()
            .name("bosk-file-history-load".to_string())
            .spawn(move || {
                let outcome = file_history_cancellable(&repo, &path, &options, &token_for_task)
                    .map_err(|err| err.to_string());
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // 快速切换文件：旧代数线程即使晚到也不得覆写当前目标槽位。
                if slot.active_generation == generation {
                    slot.result = Some((generation, outcome, elapsed_ms));
                }
            });
        if let Err(err) = spawned {
            self.state = FileHistoryLoadState::Error(format!("无法启动文件历史线程：{err}"));
            self.status = SharedString::from(format!("文件历史加载失败：{err}"));
        }
        cx.notify();
    }

    /// 刷新当前目标（保留 follow 设置）。
    pub fn refresh(&mut self, cx: &mut Context<FileHistoryPanel>) {
        if let Some(path) = self.path.clone() {
            let rev = self.rev.clone();
            let follow = self.follow;
            self.load(path, rev, follow, cx);
        }
    }

    /// 切换 follow rename（默认开）并立即重查。
    pub fn toggle_follow(&mut self, cx: &mut Context<FileHistoryPanel>) {
        let follow = !self.follow;
        if let Some(path) = self.path.clone() {
            let rev = self.rev.clone();
            self.load(path, rev, follow, cx);
        } else {
            self.follow = follow;
            cx.notify();
        }
    }

    /// 泵入口（测试手动驱动同一入口）：取回后台结果并更新 UI。
    pub fn poll_once(&mut self, cx: &mut Context<FileHistoryPanel>) -> bool {
        let latest = {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.result.take()
        };
        let Some((generation, outcome, elapsed_ms)) = latest else {
            return false;
        };
        if generation != self.generation {
            return false;
        }
        if !matches!(self.state, FileHistoryLoadState::Loading) {
            return false;
        }
        match outcome {
            Ok(result) => {
                let commits = result.commits.len();
                let truncated = result.truncated;
                let renames: Vec<String> = result
                    .commits
                    .iter()
                    .filter_map(|commit| {
                        if commit.status.has_source_path() {
                            rename_annotation(commit)
                        } else {
                            None
                        }
                    })
                    .collect();
                {
                    let mut shared = self
                        .shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    shared.commits = Arc::new(result.commits);
                    shared.truncated = truncated;
                    shared.selected = None;
                }
                self.load_ms = Some(elapsed_ms);
                self.truncated = truncated;
                self.state = FileHistoryLoadState::Ready;
                let follow_note = if self.follow {
                    match renames.first() {
                        Some(annotation) => {
                            format!("follow rename 开（已跨 rename 追踪：{annotation}）")
                        }
                        None => "follow rename 开（未检测到 rename）".to_string(),
                    }
                } else {
                    FOLLOW_OFF_NOTICE.to_string()
                };
                self.status = SharedString::from(format!(
                    "{} 条提交{} · {follow_note} · {:.1}ms",
                    commits,
                    if truncated { "（已截断）" } else { "" },
                    elapsed_ms,
                ));
                self.list.update(cx, |_, cx| cx.notify());
                cx.notify();
                true
            }
            Err(message) => {
                self.state = FileHistoryLoadState::Error(message.clone());
                self.status = SharedString::from(format!("文件历史加载失败：{message}"));
                self.list.update(cx, |_, cx| cx.notify());
                cx.notify();
                true
            }
        }
    }

    /// 点击某条历史：选中并发布到 Diff / Commit Graph。
    pub fn on_history_row_clicked(&mut self, row: usize, cx: &mut Context<FileHistoryPanel>) {
        let commit = {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let commit = shared.commits.get(row).cloned();
            if commit.is_some() {
                shared.selected = Some(row);
            }
            commit
        };
        let Some(commit) = commit else {
            return;
        };
        self.list.update(cx, |_, cx| cx.notify());
        if is_zero_oid(&commit.oid) {
            self.notice = Some(SharedString::from("该记录没有可跳转的 commit"));
            cx.notify();
            return;
        }
        let target_path = commit
            .new_path
            .clone()
            .or_else(|| commit.old_path.clone())
            .or_else(|| self.path.clone())
            .unwrap_or_default();
        match crate::panels::trigger_commit_jump(
            &self.session,
            self.bridge.as_ref(),
            &commit.oid,
            commit.subject.clone(),
            Some(target_path.clone()),
        ) {
            Ok(()) => {
                self.notice = Some(SharedString::from(format!(
                    "已在 Diff 打开 commit {} 对 {} 的变更",
                    short_oid(&commit.oid),
                    target_path,
                )));
            }
            Err(err) => {
                self.notice = Some(SharedString::from(err));
            }
        }
        cx.notify();
    }

    /// 渲染面板内容：头栏（follow 开关）+ 提示 + 虚拟列表/错误态 + 状态栏。
    pub fn render(&mut self, cx: &mut Context<FileHistoryPanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let title = match &self.path {
            None => "文件历史：尚未选择文件".to_string(),
            Some(path) => {
                let rev = self
                    .rev
                    .as_ref()
                    .map(|rev| format!(" @ {}", short_oid(rev)))
                    .unwrap_or_default();
                match &self.state {
                    FileHistoryLoadState::Ready => {
                        format!("文件历史 · {path}{rev}（{} 条提交）", self.commit_count())
                    }
                    FileHistoryLoadState::Loading => format!("文件历史 · {path}{rev}（加载中…）"),
                    FileHistoryLoadState::Error(_) => format!("文件历史 · {path}{rev}（错误）"),
                    FileHistoryLoadState::Idle => format!("文件历史 · {path}{rev}"),
                }
            }
        };
        let follow_label = if self.follow {
            "Follow rename：开"
        } else {
            "Follow rename：关"
        };
        let header = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("file-history-title")))
                    .test_support()
                    .aria_label(title.clone())
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(SharedString::from(title)),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from(
                        "file-history-toggle-follow",
                    )))
                    .test_support()
                    .aria_label(follow_label)
                    .flex_none()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if self.follow {
                        border
                    } else {
                        rgb(0xe5b445).into()
                    })
                    .text_color(if self.follow {
                        muted
                    } else {
                        rgb(0xe5b445).into()
                    })
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|panel, _event, _window, cx| {
                        if let Some(view) = panel.file_history_view_mut() {
                            view.toggle_follow(cx);
                        }
                    }))
                    .child(follow_label),
            )
            .child(
                div()
                    .id(ElementId::Name(SharedString::from("file-history-refresh")))
                    .test_support()
                    .aria_label("刷新文件历史")
                    .flex_none()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|panel, _event, _window, cx| {
                        if let Some(view) = panel.file_history_view_mut() {
                            view.refresh(cx);
                        }
                    }))
                    .child("刷新"),
            );

        let follow_notice = (!self.follow).then(|| {
            let label = format!("{FOLLOW_OFF_NOTICE}：不跨重命名追踪历史");
            div()
                .id(ElementId::Name(SharedString::from(
                    "file-history-follow-notice",
                )))
                .test_support()
                .aria_label(label.clone())
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(border)
                .text_size(px(11.0))
                .text_color(rgb(0xe5b445))
                .child(SharedString::from(label))
        });
        let notice = self.notice.clone().map(|text| {
            div()
                .id(ElementId::Name(SharedString::from("file-history-notice")))
                .test_support()
                .aria_label(text.clone())
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(border)
                .text_size(px(11.0))
                .text_color(rgb(0x8ab4f8))
                .child(text)
        });

        let body: AnyElement = match &self.state {
            FileHistoryLoadState::Idle => v_flex()
                .id(ElementId::Name(SharedString::from("file-history-idle")))
                .test_support()
                .aria_label("文件历史：尚未选择文件。可从 Diff 文件列表 / Status 文件行打开")
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_2()
                .text_size(px(12.0))
                .text_color(muted)
                .child("从 Diff 文件列表 / Status 文件行打开「文件历史」")
                .into_any_element(),
            FileHistoryLoadState::Loading => v_flex()
                .id(ElementId::Name(SharedString::from("file-history-loading")))
                .test_support()
                .aria_label("正在加载文件历史…")
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_2()
                .text_size(px(12.0))
                .text_color(muted)
                .child("正在后台运行 git log --follow --name-status -M…")
                .into_any_element(),
            FileHistoryLoadState::Error(message) => {
                let label = format!("文件历史加载失败：{message}");
                v_flex()
                    .id(ElementId::Name(SharedString::from("file-history-error")))
                    .test_support()
                    .aria_label(label.clone())
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .gap_2()
                    .text_size(px(12.0))
                    .child(
                        div()
                            .text_color(rgb(0xef6e5e))
                            .child(SharedString::from(label)),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("file-history-retry")))
                            .test_support()
                            .aria_label("重试文件历史")
                            .flex_none()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(foreground)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(|panel, _event, _window, cx| {
                                if let Some(view) = panel.file_history_view_mut() {
                                    view.refresh(cx);
                                }
                            }))
                            .child("重试"),
                    )
                    .into_any_element()
            }
            FileHistoryLoadState::Ready => v_flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(
                    h_flex()
                        .w_full()
                        .flex_none()
                        .px_2()
                        .py_0p5()
                        .gap_2()
                        .border_b_1()
                        .border_color(border)
                        .text_size(px(10.0))
                        .text_color(muted)
                        .child(div().w(px(76.0)).flex_none().child("状态"))
                        .child(div().w(px(56.0)).flex_none().child("OID"))
                        .child(div().w(px(96.0)).flex_none().child("作者"))
                        .child(div().w(px(118.0)).flex_none().child("时间 (UTC)"))
                        .child(div().flex_1().min_w_0().child("subject / old → new 路径")),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("file-history-list")))
                        .test_support()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(List::new(&self.list)),
                )
                .into_any_element(),
        };

        v_flex()
            .size_full()
            .text_color(foreground)
            .child(header)
            .when_some(follow_notice, |el, notice| el.child(notice))
            .when_some(notice, |el, notice| el.child(notice))
            .child(body)
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .flex_none()
                    .border_t_1()
                    .border_color(border)
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from("file-history-status")))
                            .test_support()
                            .aria_label(self.status.clone())
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(self.status.clone()),
                    ),
            )
    }
}

impl Drop for FileHistoryView {
    fn drop(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.cancel();
        }
    }
}
