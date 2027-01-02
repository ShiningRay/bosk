//! Blame 视图（issue #117 / #35 UI 部分）：底 dock [`crate::panels::BlamePanel`]
//! 的真实内容实现。
//!
//! # 数据流（0 主线程 IO）
//!
//! [`BlameView::set_target`] 在后台线程调用 `blame::blame_file_cancellable`
//! （`git blame --line-porcelain`，argv 数组、只读、可取消），结果写入槽位；
//! 面板泵以固定间隔非阻塞取回并更新共享行表与 `cx.notify()`。快速切换文件
//! 时旧 [`CancelToken`] 先 `cancel()`（终止 git 进程树），旧代数结果即使
//! 写完也因 generation 不匹配被丢弃，绝不串结果。
//!
//! # 虚拟列表（§8 R3）
//!
//! 逐行结果交给 [`crate::virtual_list`] 的虚拟 `List`（固定行高
//! [`BLAME_ROW_HEIGHT`]）：行号 + 短 oid + 作者 + 时间 + 代码内容；只对可视行
//! 生成元素，12k 行文件滚动帧成本与总行数无关。逐行 hover 摘要（commit
//! summary / 完整 oid / 作者时间）经 GPUI tooltip 展示。
//!
//! # 跳转
//!
//! 点击行 → 选中/滚动 Commit Graph 到该 commit（经会话跳转通道），并把选中
//! commit 发布到 [`crate::diff_view::SelectionHub`] 让 Diff 面板加载该提交；
//! 同时切到 Commit Graph / Diff 标签便于立即查看。未提交行（全零 oid）
//! 仅提示、不跳转。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use blame::{BlameLine, BlameOptions, BlameResult, CancelToken, blame_file_cancellable};
use gpui_kit::AppContext as _;
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};

use crate::commit_graph::{CommitGraphSession, format_commit_time};
use crate::diff_view::DiffBridge;
use crate::panels::BlamePanel;
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// Blame 行高（逻辑像素，固定）。
pub const BLAME_ROW_HEIGHT: f32 = 22.0;
/// 面板泵轮询间隔（加载态更密，空闲态同样轻量）。
pub const BLAME_POLL_LOADING: Duration = Duration::from_millis(16);
/// 空闲轮询间隔。
pub const BLAME_POLL_IDLE: Duration = Duration::from_millis(120);

/// Blame 加载状态（测试与渲染共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlameLoadState {
    /// 尚未选择文件。
    Idle,
    /// 后台 `git blame` 运行中。
    Loading,
    /// 已就绪。
    Ready,
    /// 失败（错误消息）。
    Error(String),
}

#[derive(Default)]
struct BlameSlot {
    /// 当前有效加载代数（切换目标时同步更新；旧线程不得覆写槽位）。
    active_generation: u64,
    result: Option<(u64, Result<BlameResult, String>, f64)>,
}

#[derive(Default)]
struct BlameShared {
    result: Option<Arc<BlameResult>>,
    selected: Option<usize>,
}

/// 取 OID 的 7 位短形式（空串返回占位）。
pub fn short_oid(oid: &str) -> String {
    if oid.is_empty() {
        "-------".to_string()
    } else {
        oid.chars().take(7).collect()
    }
}

/// 是否为 git 未提交行的全零 OID。
pub fn is_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.chars().all(|c| c == '0')
}

/// 逐行 hover 摘要：commit summary / 完整 oid / 作者时间 / 原始行号。
pub fn blame_tooltip_text(line: &BlameLine) -> String {
    let oid = if is_zero_oid(&line.oid) {
        format!("{}（未提交的工作区更改）", line.oid)
    } else {
        line.oid.clone()
    };
    format!(
        "{}\ncommit {}\n作者：{} · {}\n原始行 {} → 当前行 {}",
        line.summary,
        oid,
        line.author,
        format_commit_time(line.author_time),
        line.orig_line,
        line.final_line,
    )
}

/// 悬停摘要 tooltip 内容视图。
struct BlameTooltipView {
    text: String,
}

impl Render for BlameTooltipView {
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

/// Blame 虚拟列表行数据源（只对可视行调用 `render_row`）。
pub struct BlameRows {
    shared: Arc<Mutex<BlameShared>>,
    panel: WeakEntity<BlamePanel>,
}

impl RowProvider for BlameRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .result
            .as_ref()
            .map(|result| result.lines.len())
            .unwrap_or(0)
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
        let (line, selected) = {
            let shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(line) = shared
                .result
                .as_ref()
                .and_then(|result| result.lines.get(row))
                .cloned()
            else {
                return div().h(px(BLAME_ROW_HEIGHT)).w_full().into_any_element();
            };
            (line, shared.selected == Some(row))
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let tooltip_text = blame_tooltip_text(&line);
        let tooltip_for_build = tooltip_text.clone();
        let oid_text = if is_zero_oid(&line.oid) {
            "未提交".to_string()
        } else {
            short_oid(&line.oid)
        };
        let row_id = ElementId::Name(SharedString::from(format!("blame-row-{row}")));
        let panel = self.panel.clone();
        h_flex()
            .id(row_id)
            .test_support()
            .aria_label(tooltip_text)
            .h(px(BLAME_ROW_HEIGHT))
            .w_full()
            .flex_none()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(11.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .hover(|el| el.bg(rgb(0x1b2433)))
            .tooltip(move |_window, cx| {
                cx.new(|_| BlameTooltipView {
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
                    .update(cx, |panel, cx| panel.on_blame_row_clicked(row, cx))
                    .ok();
                if let Some(area) = area {
                    crate::panels::activate_commit_graph_panel(Some(&area), window, cx);
                    crate::panels::activate_diff_panel(Some(&area), window, cx);
                }
            })
            .child(
                div()
                    .w(px(48.0))
                    .flex_none()
                    .text_color(muted)
                    .child(SharedString::from(format!("{}", line.final_line))),
            )
            .child(
                div()
                    .w(px(58.0))
                    .flex_none()
                    .text_color(if is_zero_oid(&line.oid) {
                        rgb(0xe5b445)
                    } else {
                        rgb(0x8ab4f8)
                    })
                    .child(SharedString::from(oid_text)),
            )
            .child(
                div()
                    .w(px(110.0))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(line.author.clone())),
            )
            .child(
                div()
                    .w(px(118.0))
                    .flex_none()
                    .text_color(muted)
                    .child(SharedString::from(format_commit_time(line.author_time))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(foreground)
                    .child(SharedString::from(line.content.clone())),
            )
            .into_any_element()
    }
}

/// Blame 面板内容（由 [`BlamePanel`] 持有）。
pub struct BlameView {
    session: Arc<CommitGraphSession>,
    bridge: Option<Arc<DiffBridge>>,
    list: Entity<ListState<VirtualListDelegate<BlameRows>>>,
    shared: Arc<Mutex<BlameShared>>,
    slot: Arc<Mutex<BlameSlot>>,
    path: Option<String>,
    rev: Option<String>,
    state: BlameLoadState,
    generation: u64,
    cancel: Option<CancelToken>,
    cancelled_tasks: usize,
    load_ms: Option<f64>,
    status: SharedString,
    notice: Option<SharedString>,
}

impl BlameView {
    /// 构建 Blame 视图（由 `BlamePanel::with_entry` 调用）。
    pub(crate) fn new(
        session: Arc<CommitGraphSession>,
        bridge: Option<Arc<DiffBridge>>,
        window: &mut Window,
        cx: &mut Context<BlamePanel>,
    ) -> Self {
        let shared: Arc<Mutex<BlameShared>> = Arc::new(Mutex::new(BlameShared::default()));
        let list = virtual_list_state(
            BlameRows {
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
            slot: Arc::new(Mutex::new(BlameSlot::default())),
            path: None,
            rev: None,
            state: BlameLoadState::Idle,
            generation: 0,
            cancel: None,
            cancelled_tasks: 0,
            load_ms: None,
            status: SharedString::from("请选择文件查看逐行 blame"),
            notice: None,
        }
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    /// 虚拟列表实体（测试 / bench 驱动用）。
    pub fn list(&self) -> &Entity<ListState<VirtualListDelegate<BlameRows>>> {
        &self.list
    }

    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub fn rev(&self) -> Option<&str> {
        self.rev.as_deref()
    }

    pub fn state(&self) -> &BlameLoadState {
        &self.state
    }

    pub fn result(&self) -> Option<Arc<BlameResult>> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .result
            .clone()
    }

    pub fn line_count(&self) -> usize {
        self.result().map(|result| result.lines.len()).unwrap_or(0)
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

    /// 已取消的旧任务数（测试断言快速切换取消旧任务）。
    pub fn cancelled_tasks(&self) -> usize {
        self.cancelled_tasks
    }

    /// 当前加载代数（每次切换目标 +1；旧代数结果被丢弃）。
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 当前目标的取消令牌（测试断言已取消）。
    pub fn cancel_token(&self) -> Option<CancelToken> {
        self.cancel.clone()
    }

    /// 设置目标文件（可选 revision）并启动后台 blame；取消旧任务。
    pub fn set_target(
        &mut self,
        path: impl Into<String>,
        rev: Option<String>,
        cx: &mut Context<BlamePanel>,
    ) {
        let path = path.into();
        let rev = rev.filter(|r| !r.is_empty());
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
        self.state = BlameLoadState::Loading;
        self.load_ms = None;
        self.notice = None;
        {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.result = None;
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
            "正在运行 git blame --line-porcelain：{path}{}",
            rev.as_ref()
                .map(|r| format!(" @ {}", short_oid(r)))
                .unwrap_or_default()
        ));
        self.list.update(cx, |_, cx| cx.notify());

        let repo = self.session.repo_path().to_path_buf();
        let path_for_task = path.clone();
        let options = BlameOptions {
            rev,
            ..BlameOptions::default()
        };
        let slot = Arc::clone(&self.slot);
        let token_for_task = token.clone();
        let started = Instant::now();
        let spawned = std::thread::Builder::new()
            .name("bosk-blame-load".to_string())
            .spawn(move || {
                let outcome =
                    blame_file_cancellable(&repo, &path_for_task, &options, &token_for_task)
                        .map_err(|err| err.to_string());
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // 快速切换文件：旧代数线程即使晚到也不得覆写当前目标槽位。
                if slot.active_generation == generation {
                    slot.result = Some((generation, outcome, elapsed_ms));
                }
            });
        if let Err(err) = spawned {
            self.state = BlameLoadState::Error(format!("无法启动 blame 线程：{err}"));
            self.status = SharedString::from(format!("Blame 加载失败：{err}"));
        }
        cx.notify();
    }

    /// 刷新当前目标（重跑 git blame，不改变路径/revision）。
    pub fn refresh(&mut self, cx: &mut Context<BlamePanel>) {
        if let Some(path) = self.path.clone() {
            let rev = self.rev.clone();
            self.set_target(path, rev, cx);
        }
    }

    /// 泵入口（测试手动驱动同一入口）：取回后台结果并更新 UI。
    pub fn poll_once(&mut self, cx: &mut Context<BlamePanel>) -> bool {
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
            // 旧代结果（快速切换文件）：直接丢弃，绝不覆盖当前目标。
            return false;
        }
        if !matches!(self.state, BlameLoadState::Loading) {
            return false;
        }
        match outcome {
            Ok(result) => {
                let lines = result.lines.len();
                let commits = result.commits.len();
                {
                    let mut shared = self
                        .shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    shared.result = Some(Arc::new(result));
                    shared.selected = None;
                }
                self.load_ms = Some(elapsed_ms);
                self.state = BlameLoadState::Ready;
                self.status = SharedString::from(format!(
                    "blame {} 行 · {} 个提交 · {:.1}ms",
                    lines, commits, elapsed_ms
                ));
                self.list.update(cx, |_, cx| cx.notify());
                cx.notify();
                true
            }
            Err(message) => {
                self.state = BlameLoadState::Error(message.clone());
                self.status = SharedString::from(format!("Blame 加载失败：{message}"));
                self.list.update(cx, |_, cx| cx.notify());
                cx.notify();
                true
            }
        }
    }

    /// 点击某行：选中该行并把对应 commit 发布到 Commit Graph / Diff。
    pub fn on_blame_row_clicked(&mut self, row: usize, cx: &mut Context<BlamePanel>) {
        let line = {
            let mut shared = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let line = shared
                .result
                .as_ref()
                .and_then(|result| result.lines.get(row))
                .cloned();
            if line.is_some() {
                shared.selected = Some(row);
            }
            line
        };
        let Some(line) = line else {
            return;
        };
        self.list.update(cx, |_, cx| cx.notify());
        if is_zero_oid(&line.oid) {
            self.notice = Some(SharedString::from(
                "该行是未提交的工作区更改，没有可跳转的 commit",
            ));
            cx.notify();
            return;
        }
        let path_note = self
            .path
            .as_ref()
            .map(|path| format!("（{path}）"))
            .unwrap_or_default();
        match crate::panels::trigger_commit_jump(
            &self.session,
            self.bridge.as_ref(),
            &line.oid,
            line.summary.clone(),
            None,
        ) {
            Ok(()) => {
                self.notice = Some(SharedString::from(format!(
                    "已跳转 commit {} · {}{}",
                    short_oid(&line.oid),
                    line.summary,
                    path_note
                )));
            }
            Err(err) => {
                self.notice = Some(SharedString::from(err));
            }
        }
        cx.notify();
    }

    /// 渲染面板内容：头栏 + 提示 + 虚拟列表/错误态 + 状态栏。
    pub fn render(&mut self, cx: &mut Context<BlamePanel>) -> gpui_kit::Div {
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let title = match &self.path {
            None => "Blame：尚未选择文件".to_string(),
            Some(path) => {
                let rev = self
                    .rev
                    .as_ref()
                    .map(|rev| format!(" @ {}", short_oid(rev)))
                    .unwrap_or_default();
                match &self.state {
                    BlameLoadState::Ready => {
                        format!("Blame · {path}{rev}（{} 行）", self.line_count())
                    }
                    BlameLoadState::Loading => format!("Blame · {path}{rev}（加载中…）"),
                    BlameLoadState::Error(_) => format!("Blame · {path}{rev}（错误）"),
                    BlameLoadState::Idle => format!("Blame · {path}{rev}"),
                }
            }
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
                    .id(ElementId::Name(SharedString::from("blame-title")))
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
                    .id(ElementId::Name(SharedString::from("blame-refresh")))
                    .test_support()
                    .aria_label("刷新 Blame")
                    .flex_none()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(border)
                    .hover(|el| el.bg(rgb(0x1f2937)))
                    .on_click(cx.listener(|panel, _event, _window, cx| {
                        if let Some(view) = panel.blame_view_mut() {
                            view.refresh(cx);
                        }
                    }))
                    .child("刷新"),
            );

        let notice = self.notice.clone().map(|text| {
            div()
                .id(ElementId::Name(SharedString::from("blame-notice")))
                .test_support()
                .aria_label(text.clone())
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(border)
                .text_size(px(11.0))
                .text_color(rgb(0xe5b445))
                .child(text)
        });

        let body: AnyElement = match &self.state {
            BlameLoadState::Idle => v_flex()
                .id(ElementId::Name(SharedString::from("blame-idle")))
                .test_support()
                .aria_label(
                    "Blame：尚未选择文件。可从 Diff 文件列表 / Status 文件行 / 文件历史打开",
                )
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_2()
                .text_size(px(12.0))
                .text_color(muted)
                .child("从 Diff 文件列表 / Status 文件行 / 文件历史打开「Blame」")
                .into_any_element(),
            BlameLoadState::Loading => v_flex()
                .id(ElementId::Name(SharedString::from("blame-loading")))
                .test_support()
                .aria_label("正在加载 Blame…")
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_2()
                .text_size(px(12.0))
                .text_color(muted)
                .child("正在后台运行 git blame --line-porcelain…")
                .into_any_element(),
            BlameLoadState::Error(message) => {
                let label = format!("Blame 加载失败：{message}");
                v_flex()
                    .id(ElementId::Name(SharedString::from("blame-error")))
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
                            .id(ElementId::Name(SharedString::from("blame-retry")))
                            .test_support()
                            .aria_label("重试 Blame")
                            .flex_none()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(border)
                            .text_color(foreground)
                            .hover(|el| el.bg(rgb(0x1f2937)))
                            .on_click(cx.listener(|panel, _event, _window, cx| {
                                if let Some(view) = panel.blame_view_mut() {
                                    view.refresh(cx);
                                }
                            }))
                            .child("重试"),
                    )
                    .into_any_element()
            }
            BlameLoadState::Ready => v_flex()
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
                        .child(div().w(px(48.0)).flex_none().child("行号"))
                        .child(div().w(px(58.0)).flex_none().child("OID"))
                        .child(div().w(px(110.0)).flex_none().child("作者"))
                        .child(div().w(px(118.0)).flex_none().child("时间 (UTC)"))
                        .child(div().flex_1().min_w_0().child("代码")),
                )
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("blame-list")))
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
                            .id(ElementId::Name(SharedString::from("blame-status")))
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

impl Drop for BlameView {
    fn drop(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.cancel();
        }
    }
}
