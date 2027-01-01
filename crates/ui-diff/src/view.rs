//! DiffDemo 视图：GPUI Kit `Diff` 组件的二次封装切片（Phase 0 Day 3–5）。
//!
//! 工具栏：Split/Unified 切换（测切换耗时）、全局展开/折叠上下文、
//! 变更间跳转、帧测量（on_next_frame 连续重绘，测整窗帧耗时/FPS）、
//! GPUI 内置帧叠加开关；暂存演示（--repo 时）：行选区 → 暂存 →
//! `git diff --cached` 验证（经 diff-core），以及取消暂存与刷新。
//! 状态栏：样本信息、首屏时间、切换耗时、帧测量结果、滚动事件节奏、
//! 选区与暂存结果。

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffEvent, DiffFile, DiffLinePosition, DiffLineRange, DiffMode, DiffSide, DiffState,
};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Subscription, WeakEntity, Window, div,
};

use crate::verify;

/// 会话日志：追加写文件 + println（供真机运行后取证）。
#[derive(Clone)]
pub struct Logger(Rc<RefCell<LogInner>>);

struct LogInner {
    path: PathBuf,
}

impl Logger {
    pub fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Logger(Rc::new(RefCell::new(LogInner { path })))
    }

    pub fn log(&self, section: &str, text: &str) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let entry = format!("\n=== [{stamp}s] {section} ===\n{text}\n");
        {
            let inner = self.0.borrow();
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&inner.path)
            {
                let _ = f.write_all(entry.as_bytes());
            }
        }
        // stdout 摘要（前 400 字符，避免刷屏）。
        let head: String = text.chars().take(400).collect();
        println!("[ui-diff] {section}: {head}");
    }

    pub fn path(&self) -> PathBuf {
        self.0.borrow().path.clone()
    }
}

/// 连续帧测量结果。
#[derive(Clone, Copy, Debug)]
pub struct MeasureResult {
    pub frames: usize,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub fps: f64,
}

struct MeasureRun {
    deadline: Instant,
    stamps: Vec<Instant>,
}

fn finalize_measure(stamps: &[Instant]) -> MeasureResult {
    let mut deltas: Vec<f64> = stamps
        .windows(2)
        .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
        .collect();
    deltas.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    let frames = deltas.len() + 1;
    let avg = if deltas.is_empty() {
        0.0
    } else {
        deltas.iter().sum::<f64>() / deltas.len() as f64
    };
    let p95 = if deltas.is_empty() {
        0.0
    } else {
        let ix = ((deltas.len() as f64) * 0.95).ceil() as usize;
        deltas[(ix - 1).min(deltas.len() - 1)]
    };
    let span = stamps
        .last()
        .map(|t| (*t - stamps[0]).as_secs_f64())
        .unwrap_or(0.0);
    let fps = if span > 0.0 {
        (stamps.len() - 1) as f64 / span
    } else {
        0.0
    };
    MeasureResult {
        frames,
        avg_ms: avg,
        p95_ms: p95,
        fps,
    }
}

/// 最近窗口内的滚动（wheel）事件节奏 —— 滚动帧节奏的估计依据。
#[derive(Default)]
struct ScrollClock {
    events: Vec<Instant>,
}

impl ScrollClock {
    fn record(&mut self) {
        self.events.push(Instant::now());
        let cutoff = Instant::now() - Duration::from_secs(30);
        self.events.retain(|t| *t >= cutoff);
    }
    /// 最近 10s 内的事件间隔中位数（ms）与折算 FPS（None=样本不足）。
    fn stats(&self) -> Option<(f64, f64)> {
        let cutoff = Instant::now() - Duration::from_secs(10);
        let recent: Vec<Instant> = self.events.iter().copied().filter(|t| *t >= cutoff).collect();
        if recent.len() < 4 {
            return None;
        }
        let mut deltas: Vec<f64> = recent
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
            .collect();
        deltas.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
        let median = deltas[deltas.len() / 2];
        let fps = if median > 0.0 { 1000.0 / median } else { 0.0 };
        Some((median, fps.min(240.0)))
    }
}

fn describe_selection(range: Option<&DiffLineRange>) -> String {
    match range {
        None => "无".into(),
        Some(r) => format!(
            "{} 第 {}..={} 行（{}，end={:?}）",
            r.path(),
            r.start(),
            r.end(),
            match r.side() {
                DiffSide::Original => "旧侧",
                DiffSide::Modified => "新侧",
            },
            r.end_side()
        ),
    }
}

/// 自动流程的一个步骤。
#[derive(Clone, Copy)]
enum AutoStep {
    Measure { delay_ms: u64 },
    SwitchSplit { delay_ms: u64 },
    SwitchUnified { delay_ms: u64 },
    ScrollBottom { delay_ms: u64 },
    Stage { delay_ms: u64 },
    LogSummary { delay_ms: u64 },
}

/// 主视图。
pub struct DiffDemo {
    diff_state: Entity<DiffState>,
    /// 原始 patch 文本（暂存引擎的输入）。
    patch_text: Arc<str>,
    /// diff-core 解析结果。
    parsed: Vec<diff_core::FilePatch>,
    /// 暂存演示仓库（`--repo` 时存在）。
    repo: Option<PathBuf>,
    source_label: String,
    mode: DiffMode,
    status: String,
    started: Instant,
    first_paint: Option<Duration>,
    switch_ms: Option<f64>,
    measure: Option<MeasureRun>,
    measure_result: Option<MeasureResult>,
    scroll_clock: ScrollClock,
    auto_steps: Vec<AutoStep>,
    auto_stage_range: Option<(u32, u32)>,
    quit_after: Option<Duration>,
    log: Logger,
    measure_ms: u64,
    _subscription: Subscription,
}

impl DiffDemo {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        patch_text: Arc<str>,
        gpui_files: Vec<DiffFile>,
        parsed: Vec<diff_core::FilePatch>,
        source_label: String,
        repo: Option<PathBuf>,
        initial_mode: DiffMode,
        auto_stage_range: Option<(u32, u32)>,
        auto_bench: bool,
        quit_after: Option<Duration>,
        measure_ms: u64,
        log: Logger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let diff_state = cx.new(|cx| DiffState::new(gpui_files, cx).with_mode(initial_mode));
        let subscription = cx.subscribe_in(
            &diff_state,
            window,
            |this, _state, event: &DiffEvent, _window, cx| {
                match event {
                    DiffEvent::Scrolled => this.scroll_clock.record(),
                    DiffEvent::SelectionEnded(_) => {
                        let describe =
                            describe_selection(this.diff_state.read(cx).selected_lines().as_ref());
                        this.status = format!("选区：{describe} — 可点击「暂存选区」");
                    }
                    _ => {}
                }
                cx.notify();
            },
        );

        let mut auto_steps: Vec<AutoStep> = Vec::new();
        if auto_bench {
            auto_steps = vec![
                AutoStep::Measure { delay_ms: 2000 },
                AutoStep::SwitchSplit { delay_ms: 0 },
                AutoStep::Measure { delay_ms: 1000 },
                AutoStep::SwitchUnified { delay_ms: 0 },
                AutoStep::ScrollBottom { delay_ms: 500 },
                AutoStep::LogSummary { delay_ms: 500 },
            ];
        }
        if auto_stage_range.is_some() {
            auto_steps.push(AutoStep::Stage { delay_ms: 2500 });
        }

        let view = Self {
            diff_state,
            patch_text,
            parsed,
            repo,
            source_label,
            mode: initial_mode,
            status: "就绪。拖动行号可选行；Split/Unified 可切换；折叠行上有展开按钮。".into(),
            started: Instant::now(),
            first_paint: None,
            switch_ms: None,
            measure: None,
            measure_result: None,
            scroll_clock: ScrollClock::default(),
            auto_steps,
            auto_stage_range,
            quit_after,
            log,
            measure_ms,
            _subscription: subscription,
        };
        view.schedule_autoruns(window, cx);
        view
    }

    /// 启动自动流程（测量 / 切换 / 暂存 / 退出）的定时任务。
    fn schedule_autoruns(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.auto_steps.is_empty() && self.quit_after.is_none() {
            return;
        }
        let steps = self.auto_steps.clone();
        let quit_after = self.quit_after;
        cx.spawn_in(window, async move |this, cx| {
            for step in steps {
                let (kind, delay_ms) = match step {
                    AutoStep::Measure { delay_ms } => ("measure", delay_ms),
                    AutoStep::SwitchSplit { delay_ms } => ("switch-split", delay_ms),
                    AutoStep::SwitchUnified { delay_ms } => ("switch-unified", delay_ms),
                    AutoStep::ScrollBottom { delay_ms } => ("scroll-bottom", delay_ms),
                    AutoStep::Stage { delay_ms } => ("stage", delay_ms),
                    AutoStep::LogSummary { delay_ms } => ("log-summary", delay_ms),
                };
                if delay_ms > 0 {
                    cx.background_executor()
                        .timer(Duration::from_millis(delay_ms))
                        .await;
                }
                this.update_in(cx, move |view, window, cx| match kind {
                    "measure" => {
                        // 测量时打开 GPUI 内置帧叠加（截图证据用）。
                        window.cycle_debug_frame_overlay_mode();
                        view.start_measure(view.measure_ms, window, cx)
                    }
                    "switch-split" => view.set_mode(DiffMode::Split, window, cx),
                    "switch-unified" => view.set_mode(DiffMode::Unified, window, cx),
                    "scroll-bottom" => view.scroll_to_bottom(cx),
                    "log-summary" => view.log_summary(),
                    "stage" => view.run_stage(cx),
                    _ => {}
                })
                .ok();
            }
            if let Some(quit) = quit_after {
                cx.background_executor().timer(quit).await;
                this.update_in(cx, |view, _window, _cx| view.log_summary()).ok();
                let log_path = this
                    .update(cx, |view, _cx| view.log.path())
                    .unwrap_or_default();
                println!("[ui-diff] quitting; log at {}", log_path.display());
                cx.update(|_window, cx| cx.quit()).ok();
            }
        })
        .detach();
    }

    // ---------- 模式切换（含切换耗时测量） ----------

    pub fn set_mode(&mut self, mode: DiffMode, window: &mut Window, cx: &mut Context<Self>) {
        let t0 = Instant::now();
        self.mode = mode;
        self.diff_state.update(cx, |state, cx| state.set_mode(mode, cx));
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            // 该回调在新模式的第一帧渲染完成后执行。
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            weak.update(cx, |view, cx| {
                view.switch_ms = Some(elapsed);
                view.log.log(
                    "switch",
                    &format!("mode -> {:?}: {elapsed:.1} ms", view.mode),
                );
                cx.notify();
            })
            .ok();
        });
    }

    // ---------- 折叠 / 展开与滚动 ----------

    fn expand_all(&mut self, cx: &mut Context<Self>) {
        self.diff_state
            .update(cx, |state, cx| state.expand_unchanged(cx));
        self.status = "已展开全部上下文".into();
        cx.notify();
    }

    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.diff_state
            .update(cx, |state, cx| state.collapse_unchanged(cx));
        self.status = "已折叠上下文".into();
        cx.notify();
    }

    fn scroll_first_change(&mut self, cx: &mut Context<Self>) {
        self.diff_state.update(cx, |state, cx| state.next_change(cx));
    }

    fn scroll_prev_change(&mut self, cx: &mut Context<Self>) {
        self.diff_state
            .update(cx, |state, cx| state.previous_change(cx));
    }

    /// 滚动到 patch 最后一处变更（自动 bench 用）。
    fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        let position = self
            .parsed
            .last()
            .and_then(|f| {
                let path = f.target_path()?.to_string();
                f.hunks.last().and_then(|h| h.lines.last()).map(|l| {
                    let side = if l.new_lineno.is_some() {
                        DiffSide::Modified
                    } else {
                        DiffSide::Original
                    };
                    let line = l.new_lineno.or(l.old_lineno).unwrap_or(1) as usize;
                    DiffLinePosition::new(path, side, line)
                })
            });
        let Some(position) = position else {
            return;
        };
        self.diff_state
            .update(cx, |state, cx| state.scroll_to_line(position, cx));
        self.status = "已滚动到最后一处变更".into();
        cx.notify();
    }

    // ---------- 帧测量（on_next_frame 连续重绘） ----------

    pub fn start_measure(
        &mut self,
        measure_ms: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ms = if measure_ms == 0 { 5_000 } else { measure_ms };
        self.measure = Some(MeasureRun {
            deadline: Instant::now() + Duration::from_millis(ms),
            stamps: vec![Instant::now()],
        });
        self.status = format!("帧测量中（{ms} ms 连续重绘整窗）…");
        let weak = cx.entity().downgrade();
        Self::chain_measure(&weak, window);
        self.log
            .log("measure", &format!("start {ms} ms continuous redraw"));
        cx.notify();
    }

    fn chain_measure(weak: &WeakEntity<Self>, window: &mut Window) {
        let weak = weak.clone();
        window.on_next_frame(move |window, cx| {
            // 该回调在当前帧渲染完成后执行；时间戳即帧完成时刻。
            weak.update(cx, |view, cx| {
                let Some(mut run) = view.measure.take() else {
                    return;
                };
                run.stamps.push(Instant::now());
                if Instant::now() < run.deadline {
                    view.measure = Some(run);
                    Self::chain_measure(&weak, window);
                } else {
                    let result = finalize_measure(&run.stamps);
                    view.measure_result = Some(result);
                    view.status = format!(
                        "帧测量完成：{} 帧，平均 {:.2} ms/帧，p95 {:.2} ms，≈{:.0} FPS（方法：on_next_frame 连续重绘整窗）",
                        result.frames, result.avg_ms, result.p95_ms, result.fps
                    );
                    view.log.log(
                        "measure-result",
                        &format!(
                            "frames={} avg_ms={:.2} p95_ms={:.2} fps={:.1}",
                            result.frames, result.avg_ms, result.p95_ms, result.fps
                        ),
                    );
                }
                cx.notify();
            })
            .ok();
        });
    }

    // ---------- 行选区 → 暂存 → 验证 ----------

    pub fn run_stage(&mut self, cx: &mut Context<Self>) {
        // 选区来源：真实 UI 选区；--auto-stage 时直接用命令行给的范围
        // （DiffState 的程序化选区会被其内部文本选区同步清掉，不可依赖）。
        let range = if let Some((a, b)) = self.auto_stage_range {
            let range = self
                .parsed
                .first()
                .and_then(|f| f.target_path().map(|p| (p.to_string(), f)))
                .map(|(p, _)| DiffLineRange::new(p, DiffSide::Modified, a as usize, b as usize));
            let Some(range) = range else {
                self.status = "当前 patch 没有文件，无法自动选区".into();
                cx.notify();
                return;
            };
            // 视图内也高亮这段选区（尽力而为，不作为数据来源）。
            let for_view = range.clone();
            self.diff_state
                .update(cx, |state, cx| state.set_selected_lines(Some(for_view), cx));
            range
        } else {
            let selection = self.diff_state.read(cx).selected_lines();
            let Some(range) = selection else {
                self.status = "请先在 diff 中选择若干行（拖动行号）".into();
                cx.notify();
                return;
            };
            range
        };
        self.execute_stage(range, cx);
    }

    /// 用给定的行范围执行暂存与验证（按钮与自动流程共用路径）。
    fn execute_stage(&mut self, range: DiffLineRange, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            self.status = "未指定 --repo，暂存演示不可用".into();
            cx.notify();
            return;
        };
        let path = range.path().to_string();
        let Some(file_patch) = self
            .parsed
            .iter()
            .find(|f| f.target_path() == Some(path.as_str()))
        else {
            self.status = format!("选区文件 {path} 不在当前 patch 中");
            self.log.log("stage-error", &self.status);
            cx.notify();
            return;
        };

        let report = verify::stage_and_verify(&repo, file_patch, &range, &self.log);
        self.status = report.status.clone();
        self.log.log("stage-result", &report.summary);
        if report.success {
            // 暂存成功后重读真实 diff（被暂存的行从未暂存 diff 中消失）。
            self.refresh_diff(cx);
            self.log.log("refresh", "diff reloaded after staging");
        }
        cx.notify();
    }

    pub fn run_unstage(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let selection = self.diff_state.read(cx).selected_lines();
        let Some(range) = selection else {
            self.status = "请先选择要取消暂存的行".into();
            cx.notify();
            return;
        };
        let path = range.path().to_string();
        let Some(file_patch) = self
            .parsed
            .iter()
            .find(|f| f.target_path() == Some(path.as_str()))
        else {
            return;
        };
        let marks = verify::marks_for_range(file_patch, &range);
        let sel = diff_core::selection_for_line_marks(file_patch, &marks);
        match diff_core::unstage_selection(&repo, file_patch, &sel) {
            Ok(()) => {
                self.status = "已取消暂存（--reverse --cached）".into();
                self.log.log("unstage", "reverse apply ok");
                self.refresh_diff(cx);
            }
            Err(e) => {
                self.status = format!("取消暂存失败：{e}");
                self.log.log("unstage-error", &format!("{e}"));
            }
        }
        cx.notify();
    }

    /// 重新读取仓库的真实未暂存 diff 并替换视图内容。
    fn refresh_diff(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.repo.clone() else {
            return;
        };
        let text = match diff_core::gitcli::git_text(
            &repo,
            &["-c", "core.autocrlf=false", "diff"],
        ) {
            Ok(t) => t,
            Err(e) => {
                self.status = format!("读取 git diff 失败：{e}");
                return;
            }
        };
        let files = match DiffFile::parse(&text) {
            Ok(f) => f,
            Err(e) => {
                self.status = format!("解析 git diff 失败：{e}");
                return;
            }
        };
        self.patch_text = Arc::from(text.as_str());
        self.parsed = diff_core::parse_patch(&text).unwrap_or_default();
        self.diff_state
            .update(cx, |state, cx| state.set_files(files, cx));
    }

    fn log_summary(&mut self) {
        let mut text = String::new();
        if let Some(fp) = self.first_paint {
            text.push_str(&format!(
                "first_paint_ms={:.1}\n",
                fp.as_secs_f64() * 1000.0
            ));
        }
        if let Some(sw) = self.switch_ms {
            text.push_str(&format!("switch_ms={sw:.1}\n"));
        }
        if let Some(m) = self.measure_result {
            text.push_str(&format!(
                "measure frames={} avg_ms={:.2} p95_ms={:.2} fps={:.1}\n",
                m.frames, m.avg_ms, m.p95_ms, m.fps
            ));
        }
        if let Some((median, fps)) = self.scroll_clock.stats() {
            text.push_str(&format!(
                "scroll_event_median_ms={median:.2} est_fps={fps:.0}\n"
            ));
        }
        self.log.log("summary", &text);
    }

    // ---------- 渲染 ----------

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.entity().downgrade();

        let row1 = h_flex().gap_2().items_center().child(
            Button::new("mode-toggle")
                .label(match self.mode {
                    DiffMode::Unified => "切到 Split",
                    DiffMode::Split => "切到 Unified",
                    _ => "切换模式",
                })
                .primary()
                .on_click({
                    let weak = weak.clone();
                    move |_, window, cx| {
                        weak.update(cx, |view, cx| {
                            let next = match view.mode {
                                DiffMode::Unified => DiffMode::Split,
                                DiffMode::Split => DiffMode::Unified,
                                _ => DiffMode::Unified,
                            };
                            view.set_mode(next, window, cx);
                        })
                        .ok();
                    }
                }),
        );

        let row1 = row1
            .child(
                Button::new("expand").label("展开上下文").on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        weak.update(cx, |view, cx| view.expand_all(cx)).ok();
                    }
                }),
            )
            .child(
                Button::new("collapse").label("折叠上下文").on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        weak.update(cx, |view, cx| view.collapse_all(cx)).ok();
                    }
                }),
            )
            .child(
                Button::new("next-change").label("↓ 下一处变更").on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        weak.update(cx, |view, cx| view.scroll_first_change(cx)).ok();
                    }
                }),
            )
            .child(
                Button::new("prev-change").label("↑ 上一处变更").on_click({
                    let weak = weak.clone();
                    move |_, _, cx| {
                        weak.update(cx, |view, cx| view.scroll_prev_change(cx)).ok();
                    }
                }),
            );

        let row2 = h_flex()
            .gap_2()
            .items_center()
            .child(
                Button::new("measure")
                    .label(format!("帧测量 {}ms", self.measure_ms))
                    .on_click({
                        let weak = weak.clone();
                        let measure_ms = self.measure_ms;
                        move |_, window, cx| {
                            weak.update(cx, |view, cx| {
                                view.start_measure(measure_ms, window, cx)
                            })
                            .ok();
                        }
                    }),
            )
            .child(
                Button::new("gpui-overlay").label("GPUI 帧叠加").on_click(
                    |_, window, _| {
                        window.cycle_debug_frame_overlay_mode();
                    },
                ),
            );

        let mut bar = v_flex()
            .gap_1()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(row1)
            .child(row2);
        if self.repo.is_some() {
            bar = bar.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("stage")
                            .label("暂存选区 → git apply --cached")
                            .primary()
                            .on_click({
                                let weak = weak.clone();
                                move |_, _, cx| {
                                    weak.update(cx, |view, cx| view.run_stage(cx)).ok();
                                }
                            }),
                    )
                    .child(
                        Button::new("unstage").label("取消暂存（--reverse）").on_click({
                            let weak = weak.clone();
                            move |_, _, cx| {
                                weak.update(cx, |view, cx| view.run_unstage(cx)).ok();
                            }
                        }),
                    )
                    .child(
                        Button::new("refresh").label("刷新 diff").on_click({
                            let weak = weak.clone();
                            move |_, _, cx| {
                                weak.update(cx, |view, cx| view.refresh_diff(cx)).ok();
                            }
                        }),
                    ),
            );
        }
        bar
    }

    fn render_status(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let patch_lines = self.patch_text.lines().count();
        let first_paint = self
            .first_paint
            .map(|d| format!("{:.0}ms", d.as_secs_f64() * 1000.0))
            .unwrap_or_else(|| "…".into());
        let switch = self
            .switch_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "—".into());
        let measure = self
            .measure_result
            .map(|m| format!("{:.1}ms/p95 {:.1}ms/≈{:.0}fps", m.avg_ms, m.p95_ms, m.fps))
            .unwrap_or_else(|| "—".into());
        let scroll = self
            .scroll_clock
            .stats()
            .map(|(median, fps)| format!("{median:.1}ms 间隔 ≈{fps:.0}fps"))
            .unwrap_or_else(|| "—".into());
        let repo = self
            .repo
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "未指定".into());
        let selection = describe_selection(self.diff_state.read(cx).selected_lines().as_ref());
        h_flex()
            .flex_wrap()
            .gap_x_4()
            .gap_y_1()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(format!(
                "样本：{} | patch {patch_lines} 行 | 模式 {:?} | PID {}",
                self.source_label,
                self.mode,
                std::process::id()
            ))
            .child(format!(
                "首屏：{first_paint} | 切换：{switch} | 帧测量：{measure} | 滚动事件：{scroll}"
            ))
            .child(format!("仓库：{repo}"))
            .child(format!("选区：{selection}"))
            .child(format!("状态：{}", self.status))
    }
}

impl Render for DiffDemo {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 首屏时间：进程启动（DiffDemo 持有的 started）到第一次 render。
        if self.first_paint.is_none() {
            let first = self.started.elapsed();
            self.first_paint = Some(first);
            self.log.log(
                "first-paint",
                &format!(
                    "first view render at {:.1} ms",
                    first.as_secs_f64() * 1000.0
                ),
            );
        }
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_toolbar(cx))
            .child(self.render_status(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(Diff::new(&self.diff_state)),
            )
    }
}
