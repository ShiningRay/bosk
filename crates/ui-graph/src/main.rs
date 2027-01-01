//! ui-graph：Commit Graph 视图切片（数据源已迁移到正式 GitEngine trait，
//! docs/plan.md §6.1/§6.2、issue #10）。
//!
//! - 数据源：CLI 传入仓库路径（默认 1M 提交合成基准仓），启动即由
//!   `GitEngine::stream_commits` 后台线程流式读前 N（默认 10,000）条提交；
//!   12ms 轮询聚合，每轮只 notify 一次（§6.3 异步纪律）。
//! - 泳道：git-graph 窗口化状态机逐行产出布局；行内 `canvas` 只画可视行。
//! - 交互：滚动、hash 前缀跳转（输入框回车）、分支/标签点击跳转。
//! - `--bench`：窗口内脚本化实测加载/首屏/滚动帧间隔/跳转延迟，打印到
//!   stdout；RSS 由外部 Get-Process 采样（见报告，不在进程内采）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui_kit::TaskExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListDelegate, ListItem, ListState};
use gpui_kit::component::{ActiveTheme, IndexPath};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, Entity, IntoElement, ParentElement as _,
    PathBuilder, Pixels, Render, ScrollStrategy, SharedString, Styled as _, Subscription,
    TitlebarOptions, WeakEntity, Window, WindowOptions, canvas, div, fill, point, px, rgb, size,
};

use git_engine::{
    CHUNK_SIZE, CommitQuery, CommitRow, CommitStream, DEFAULT_MAX_COUNT, DrainEvent, DrainOutcome,
    GitEngine, Oid, RefKind, open,
};
use git_graph::{GraphBuilder, LaneRow};

/// 行高与泳道列布局（逻辑像素）。
const ROW_HEIGHT: f32 = 26.0;
const LANE_SPACING: f32 = 16.0;
const CANVAS_W: f32 = 150.0;

const WINDOW_TITLE: &str = "Bosk Phase 1 · Commit Graph";

fn h_flex() -> gpui_kit::Div {
    div().flex().flex_row()
}

fn v_flex() -> gpui_kit::Div {
    div().flex().flex_col()
}

/// 泳道 8 色调色板（与 git_graph::DEFAULT_PALETTE_LEN 对齐）。
const PALETTE: [u32; 8] = [
    0x4c8bf5, 0x2fbf71, 0xe5b445, 0xef6e5e, 0x9a6ee8, 0x3fc1c9, 0xd17bb8, 0x8a9299,
];

fn lane_color(i: u8) -> gpui_kit::Hsla {
    rgb(PALETTE[i as usize % PALETTE.len()]).into()
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Args {
    repo: PathBuf,
    max_count: usize,
    bench: bool,
    verify: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        repo: PathBuf::from(r"C:\Users\ShiningRay\bench-fixtures\repo-1m"),
        max_count: DEFAULT_MAX_COUNT,
        bench: false,
        verify: false,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bench" => args.bench = true,
            "--verify" => args.verify = true,
            "--count" => {
                if let Some(v) = it.next() {
                    args.max_count = v.parse().expect("--count N");
                }
            }
            other => args.repo = PathBuf::from(other),
        }
    }
    args
}

// ---------------------------------------------------------------------------
// 共享模型：GraphView 与 List 委托共读的快照。主线程独占访问，Mutex 仅为
// 让委托持有共享所有权而非实体弱引用（无实际锁竞争）。
// ---------------------------------------------------------------------------

struct RefEntry {
    name: String,
    kind: RefKind,
    is_head: bool,
    row: usize,
}

struct SharedModel {
    rows: Vec<CommitRow>,
    lanes: Vec<LaneRow>,
    hash_to_row: HashMap<Oid, usize>,
    refs: Vec<RefEntry>,
    selected: Option<usize>,
    max_lanes: usize,
    lane_reuse: usize,
}

impl SharedModel {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            lanes: Vec::new(),
            hash_to_row: HashMap::new(),
            refs: Vec::new(),
            selected: None,
            max_lanes: 0,
            lane_reuse: 0,
        }
    }

    /// hash 前缀查找（完整 hash 精确命中优先，前缀取首条）。
    fn find_by_hash(&self, query: &str) -> Option<usize> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Ok(oid) = Oid::from_hex(q)
            && let Some(row) = self.hash_to_row.get(&oid)
        {
            return Some(*row);
        }
        (0..self.rows.len()).find(|&i| self.rows[i].oid.starts_with_hex(q))
    }
}

// ---------------------------------------------------------------------------
// 实测埋点
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Metrics {
    t_open: Option<Instant>,
    /// 帧间隔回（Instant, delta_ms），bench 模式下全程记录。
    frames: Vec<(Instant, f64)>,
    first_batch_ms: Option<f64>,
    first_paint_ms: Option<f64>,
    load_ms: Option<f64>,
    /// 滚动窗口起始帧下标与帧数（测 p50/p99 用）。
    scroll_start_frame: usize,
    scroll_frames: usize,
    scroll_distance_px: f64,
    reader_elapsed_ms: Option<u128>,
    cutoff_applied: Option<bool>,
    jumps: Vec<(usize, f64)>,
    verify_summary: Option<String>,
}

impl Metrics {
    fn scroll_deltas(&self) -> Vec<f64> {
        self.frames
            .iter()
            .skip(self.scroll_start_frame)
            .take(self.scroll_frames)
            .map(|(_, d)| *d)
            .filter(|d| *d > 0.0)
            .collect()
    }

    fn percentile_of_scroll(&self, p: f64) -> Option<f64> {
        let mut ds = self.scroll_deltas();
        if ds.is_empty() {
            return None;
        }
        ds.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ix = ((ds.len() as f64 - 1.0) * p).round() as usize;
        Some(ds[ix.min(ds.len() - 1)])
    }

    fn print_report(&self) {
        if let Some(t) = self.first_batch_ms {
            println!("BENCH first_batch_ms={t:.1}");
        }
        if let Some(t) = self.first_paint_ms {
            println!("BENCH first_paint_ms={t:.1}");
        }
        if let Some(t) = self.load_ms {
            println!("BENCH load_ms={t:.1}");
        }
        if let Some(e) = self.reader_elapsed_ms {
            println!("BENCH engine_reader_ms={e}");
        }
        if let Some(applied) = self.cutoff_applied {
            println!("BENCH cutoff_applied={applied}");
        }
        let deltas = self.scroll_deltas();
        println!(
            "BENCH scroll_frames={} distance_px={:.0}",
            deltas.len(),
            self.scroll_distance_px
        );
        if let Some(p99) = self.percentile_of_scroll(0.99) {
            let p50 = self.percentile_of_scroll(0.50).unwrap_or(0.0);
            let mut sorted = deltas.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = sorted[sorted.len() / 2];
            println!("BENCH scroll_frame_p50_ms={p50:.2}");
            println!("BENCH scroll_frame_p99_ms={p99:.2}");
            println!("BENCH scroll_fps_median_est={:.1}", 1000.0 / median);
        }
        for (row, ms) in &self.jumps {
            println!("BENCH jump_row={row} latency_ms={ms:.2}");
        }
        if let Some(v) = &self.verify_summary {
            println!("BENCH {v}");
        }
        println!("BENCH done");
    }
}

type SharedMetrics = Arc<Mutex<Metrics>>;

// ---------------------------------------------------------------------------
// bench 状态机（帧回调推进）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BenchPhase {
    Idle,
    WaitFirstPaint,
    WaitLoaded,
    Scroll,
    JumpQueue,
    Done,
}

// ---------------------------------------------------------------------------
// List 委托
// ---------------------------------------------------------------------------

struct CommitListDelegate {
    model: Arc<Mutex<SharedModel>>,
}

impl ListDelegate for CommitListDelegate {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _cx: &gpui_kit::App) -> usize {
        self.model.lock().unwrap().rows.len()
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let model = self.model.lock().unwrap();
        let row_ix = ix.row;
        let row = model.rows.get(row_ix)?;
        let lane = model.lanes.get(row_ix)?;
        let selected = model.selected == Some(row_ix);
        Some(commit_row_item(row_ix, row, lane, selected))
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.model.lock().unwrap().selected = ix.map(|ix| ix.row);
    }
}

/// 单行提交：泳道 canvas + hash + 装饰 + subject + author + 时间。
fn commit_row_item(row_ix: usize, row: &CommitRow, lane: &LaneRow, selected: bool) -> ListItem {
    let canvas_el = lane_canvas(lane);
    let hash = SharedString::from(row.oid.hex_prefix(7));
    let subject = SharedString::from(row.subject.clone());
    let author = SharedString::from(row.author.clone());
    let date = SharedString::from(format_commit_time(row.commit_time));

    let mut line = h_flex()
        .h(px(ROW_HEIGHT))
        .w_full()
        .gap_2()
        .px_2()
        .items_center()
        .text_size(px(12.0))
        .when(selected, |el| el.bg(rgb(0x24304a)))
        .child(
            div()
                .w(px(CANVAS_W))
                .h(px(ROW_HEIGHT))
                .flex_none()
                .child(canvas_el),
        )
        .child(
            div()
                .w(px(64.0))
                .flex_none()
                .text_color(rgb(0x8a9299))
                .child(hash),
        );
    for r in &row.refs {
        let color = match r.kind {
            RefKind::LocalBranch => {
                if r.is_head {
                    0x4c8bf5
                } else {
                    0x2fbf71
                }
            }
            RefKind::RemoteBranch => 0x9a6ee8,
            RefKind::Tag => 0xe5b445,
        };
        line = line.child(
            div()
                .flex_none()
                .px_1()
                .rounded_sm()
                .bg(rgb(color).opacity(0.18))
                .text_color(rgb(color))
                .text_size(px(11.0))
                .child(SharedString::from(r.name.clone())),
        );
    }
    line = line
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .child(subject),
        )
        .child(
            div()
                .w(px(110.0))
                .flex_none()
                .text_color(rgb(0x8a9299))
                .text_size(px(11.0))
                .child(author),
        )
        .child(
            div()
                .w(px(130.0))
                .flex_none()
                .text_color(rgb(0x8a9299))
                .text_size(px(11.0))
                .child(date),
        );

    ListItem::new(gpui_kit::ElementId::Name(SharedString::from(format!(
        "commit-{row_ix}"
    ))))
    .selected(selected)
    .child(line)
}

fn format_commit_time(unix: i64) -> String {
    // 与 git 同样按 UTC 展示（切片不需要本地时区精度）。
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// 天数 -> 公历年月日（Howard Hinnant civil_from_days 算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------
// 泳道 canvas：竖线（上行/贯通）、dot、直线/弧线下行边。
// ---------------------------------------------------------------------------

fn lane_canvas(lane: &LaneRow) -> impl IntoElement {
    let lane = lane.clone();
    canvas(
        move |bounds, _window, _cx| bounds,
        move |bounds, _prep, window, _cx| {
            let origin = bounds.origin;
            let h = bounds.size.height;
            let lane_x = |l: u16| origin.x + px(LANE_SPACING * l as f32 + 8.0);

            for (l, c) in &lane.entering {
                let x = lane_x(*l);
                let height = if *l == lane.dot_lane { h / 2.0 } else { h };
                window.paint_quad(fill(
                    Bounds {
                        origin: point(x - px(1.0), origin.y),
                        size: size(px(2.0), height),
                    },
                    lane_color(*c),
                ));
            }

            let dot_c = lane_x(lane.dot_lane);
            let dot_bounds = Bounds {
                origin: point(dot_c - px(4.0), origin.y + h / 2.0 - px(4.0)),
                size: size(px(8.0), px(8.0)),
            };
            window.paint_quad(fill(dot_bounds, lane_color(lane.dot_color)).corner_radii(px(4.0)));

            for (_, to, c) in &lane.exits {
                let x_to = lane_x(*to);
                let color = lane_color(*c);
                if *to == lane.dot_lane {
                    window.paint_quad(fill(
                        Bounds {
                            origin: point(dot_c - px(1.0), origin.y + h / 2.0),
                            size: size(px(2.0), h / 2.0),
                        },
                        color,
                    ));
                } else {
                    let mut path = PathBuilder::stroke(px(2.0));
                    path.move_to(point(dot_c, origin.y + h / 2.0));
                    path.curve_to(point(x_to, origin.y + h), point(x_to, origin.y + h / 2.0));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
        },
    )
}

// ---------------------------------------------------------------------------
// 主视图
// ---------------------------------------------------------------------------

struct GraphView {
    model: Arc<Mutex<SharedModel>>,
    builder: GraphBuilder<String>,
    /// 正式 GitEngine trait 的句柄（Alpha-0 视图直接消费 trait 对象）。
    engine: Option<std::sync::Arc<dyn GitEngine>>,
    rx: Option<CommitStream>,
    list: Entity<ListState<CommitListDelegate>>,
    input: Entity<InputState>,
    metrics: SharedMetrics,
    repo: PathBuf,
    bench: BenchPhase,
    /// bench 跳转队列（行号）。
    jump_queue: Vec<usize>,
    /// 进行中的跳转观测（row, 触发时刻, 触发时 offset.y）。
    jump_pending: Option<(usize, Instant, Pixels)>,
    /// `--verify`：加载完成后与系统 git CLI 对照校验。
    verify_requested: bool,
    _subscription: Subscription,
}

impl GraphView {
    fn new(
        args: &Args,
        metrics: SharedMetrics,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let model = Arc::new(Mutex::new(SharedModel::new()));
        // 打开引擎 + 启动流式读取；失败不 panic（状态栏/日志透出错误）。
        let mut engine_error: Option<String> = None;
        let engine: Option<Arc<dyn GitEngine>> = match open(&args.repo) {
            Ok(engine) => Some(Arc::new(engine)),
            Err(err) => {
                println!("ENGINE ERROR {err}");
                engine_error = Some(err.to_string());
                None
            }
        };
        let rx: Option<CommitStream> = engine.as_ref().and_then(|engine| {
            match engine.stream_commits(CommitQuery {
                max_count: args.max_count,
                chunk_size: CHUNK_SIZE,
                ..Default::default()
            }) {
                Ok(stream) => Some(stream),
                Err(err) => {
                    println!("ENGINE ERROR {err}");
                    engine_error = Some(err.to_string());
                    None
                }
            }
        });
        if let Some(msg) = engine_error {
            metrics.lock().unwrap().verify_summary = Some(format!("engine_error={msg}"));
        }
        metrics.lock().unwrap().t_open = Some(Instant::now());

        let list = cx.new(|cx| {
            ListState::new(
                CommitListDelegate {
                    model: model.clone(),
                },
                window,
                cx,
            )
        });
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("hash 前缀，回车跳转（例：070f6bd）")
        });
        let view_weak = cx.weak_entity();
        let subscription =
            cx.subscribe_in(&input, window, move |this, state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let q = state.read(cx).value().trim().to_string();
                    let row = this.model.lock().unwrap().find_by_hash(&q);
                    match row {
                        Some(row) => {
                            println!("JUMP request hash={q} -> row {row}");
                            jump_to(&view_weak, row, window, cx);
                        }
                        None => println!("JUMP miss hash={q}"),
                    }
                }
            });

        // 聚合泵：12ms 轮询非阻塞通道，每轮聚合一批并只 notify 一次。
        cx.spawn(async move |this, cx| {
            loop {
                let finished = this.update(cx, |view, cx| view.pump(cx)).unwrap_or(true);
                if finished {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(12))
                    .await;
            }
        })
        .detach();

        let view = Self {
            model,
            builder: GraphBuilder::default(),
            engine,
            rx,
            list,
            input,
            metrics,
            repo: args.repo.clone(),
            bench: if args.bench {
                BenchPhase::WaitFirstPaint
            } else {
                BenchPhase::Idle
            },
            jump_queue: Vec::new(),
            jump_pending: None,
            verify_requested: args.verify,
            _subscription: subscription,
        };
        if args.bench {
            let weak = cx.weak_entity();
            let metrics = view.metrics.clone();
            window.on_next_frame(move |window, cx| bench_frame_tick(weak, metrics, window, cx));
        }
        view
    }
    /// 非阻塞聚合后台批次；返回读取是否已完结（含失败）。
    fn pump(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return true;
        };
        let mut got_data = false;
        let mut done = false;
        let mut failed: Option<String> = None;
        let metrics = self.metrics.clone();
        {
            let mut model = self.model.lock().unwrap();
            let builder = &mut self.builder;
            let outcome = git_engine::drain_available(rx, |event| match event {
                DrainEvent::Batch { start_index, rows } => {
                    got_data = true;
                    {
                        let mut metrics = metrics.lock().unwrap();
                        if metrics.first_batch_ms.is_none() {
                            let t0 = metrics.t_open.unwrap();
                            metrics.first_batch_ms =
                                Some(Instant::now().duration_since(t0).as_secs_f64() * 1000.0);
                        }
                    }
                    let start_row = model.rows.len();
                    debug_assert_eq!(start_index, start_row, "批次必须连续无重叠");
                    for (i, row) in rows.iter().enumerate() {
                        model.hash_to_row.insert(row.oid, start_row + i);
                        let parents: Vec<String> =
                            row.parents.iter().map(|p| p.to_string()).collect();
                        model
                            .lanes
                            .push(builder.push(row.oid.to_string(), &parents));
                        for r in &row.refs {
                            model.refs.push(RefEntry {
                                name: r.name.clone(),
                                kind: r.kind,
                                is_head: r.is_head,
                                row: start_row + i,
                            });
                        }
                    }
                    model.rows.extend(rows);
                    let stats = builder.stats();
                    model.max_lanes = stats.max_lanes;
                    model.lane_reuse = stats.lane_reuse_count;
                }
                DrainEvent::Done {
                    total,
                    elapsed_ms,
                    cutoff_applied,
                } => {
                    let loaded = model.rows.len();
                    if loaded != total {
                        println!("WARN engine_total={total} loaded={loaded}");
                    }
                    let mut metrics = metrics.lock().unwrap();
                    metrics.reader_elapsed_ms = Some(elapsed_ms);
                    metrics.cutoff_applied = Some(cutoff_applied);
                }
            });
            match outcome {
                DrainOutcome::Pending => {}
                DrainOutcome::Finished => done = true,
                DrainOutcome::Failed(msg) => {
                    done = true;
                    failed = Some(msg);
                }
            }
        }

        // 每次聚合只 notify 一次（§6.3 限频纪律）。
        if got_data {
            self.list.update(cx, |_, cx| cx.notify());
            cx.notify();
        }

        if !done {
            return false;
        }

        // 完结收尾：收掉接收端，记录 load_ms 与概览（Done 事件已在泵内记账）。
        if let Some(rx) = self.rx.take() {
            let mut metrics = self.metrics.lock().unwrap();
            drop(rx);
            if metrics.load_ms.is_none()
                && let Some(t0) = metrics.t_open
            {
                metrics.load_ms = Some(Instant::now().duration_since(t0).as_secs_f64() * 1000.0);
            }
        }
        let (loaded, max_lanes, reuse) = {
            let model = self.model.lock().unwrap();
            (model.rows.len(), model.max_lanes, model.lane_reuse)
        };
        if let Some(msg) = &failed {
            println!("ENGINE ERROR {msg}");
            self.metrics.lock().unwrap().verify_summary = Some(format!("engine_error={msg}"));
        }
        // 引擎快照信息进日志（graph 状态对 generation cutoff 行为至关重要）。
        let engine_note = self
            .engine
            .as_ref()
            .map(|engine| {
                let info = engine.repo_info();
                match &info.commit_graph {
                    git_engine::CommitGraphInfo::Present {
                        commit_count,
                        generations_available,
                        ..
                    } => {
                        format!("graph=present(commits={commit_count},gen={generations_available})")
                    }
                    git_engine::CommitGraphInfo::Absent => "graph=absent".to_string(),
                }
            })
            .unwrap_or_else(|| "engine=none".to_string());
        println!("LOADED rows={loaded} max_lanes={max_lanes} lane_reuse={reuse} {engine_note}");
        if self.verify_requested {
            // 实跑对照：与系统 git CLI 的 count/集合/date-order/子先父后全量
            // 比对（rev-list --max-count 与引擎窗口同宽）。后台线程执行。
            let repo = self.repo.clone();
            let rows = self.model.lock().unwrap().rows.clone();
            let metrics = self.metrics.clone();
            let limit = rows.len();
            std::thread::spawn(move || {
                let report = git_engine::verify::verify_against_git_cli(&repo, &rows, limit);
                let summary = git_engine::verify::summarize(&report);
                println!("VERIFY {summary}");
                metrics.lock().unwrap().verify_summary = Some(summary);
            });
        }
        if matches!(
            self.bench,
            BenchPhase::WaitLoaded | BenchPhase::WaitFirstPaint
        ) {
            self.bench = BenchPhase::Scroll;
            let rows = self.model.lock().unwrap().rows.len();
            self.jump_queue = build_jump_targets(rows);
        }
        true
    }

    /// 跳转：设置选中 + 虚拟列表滚动，并装帧观测链回填延迟。
    fn jump_to_inner(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        {
            let mut model = self.model.lock().unwrap();
            if row >= model.rows.len() {
                return;
            }
            model.selected = Some(row);
        }
        let handle = self.list.read(cx).scroll_handle().base_handle().clone();
        let pre_y = handle.offset().y;
        self.jump_pending = Some((row, Instant::now(), pre_y));
        self.list
            .read(cx)
            .scroll_handle()
            .scroll_to_item(row, ScrollStrategy::Top);
        cx.notify();
        // 观测链必须延迟到下一帧：此刻实体正在 update 闭包内被可变借用，
        // 同步启动 watch_jump 的实体重入读会失败（静默断链）。
        let view_weak = cx.weak_entity();
        let metrics = self.metrics.clone();
        window.on_next_frame(move |window, cx| watch_jump(view_weak, metrics, window, cx));
    }
}

/// 每帧检查跳转观测：offset 离开原值即算生效；2s 超时兜底。
/// bench 模式下测量完成后接力队列里的下一个跳转，队列空则收尾出报告。
fn watch_jump(
    view: WeakEntity<GraphView>,
    metrics: SharedMetrics,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let Ok(pending) = view.read_with(cx, |gv, _| gv.jump_pending) else {
        return;
    };
    let Some((row, t0, pre_y)) = pending else {
        return;
    };
    let now_y = view
        .read_with(cx, |gv, app| {
            gv.list.read(app).scroll_handle().base_handle().offset().y
        })
        .unwrap_or(pre_y);
    if (f32::from(now_y) - f32::from(pre_y)).abs() > 0.5 || t0.elapsed() > Duration::from_secs(2) {
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        metrics.lock().unwrap().jumps.push((row, ms));
        println!("JUMP measured row={row} latency_ms={ms:.2}");
        let _ = view.update(cx, |gv, _cx| {
            gv.jump_pending = None;
            if gv.bench == BenchPhase::JumpQueue && gv.jump_queue.is_empty() {
                gv.bench = BenchPhase::Done;
                gv.metrics.lock().unwrap().print_report();
            }
        });
        return;
    }
    let metrics2 = metrics.clone();
    window.on_next_frame(move |window, cx| watch_jump(view, metrics2, window, cx));
}

fn build_jump_targets(rows: usize) -> Vec<usize> {
    if rows == 0 {
        return vec![];
    }
    let mid = rows / 2;
    let tail = rows.saturating_sub(3);
    vec![mid, tail, 0]
}

/// 统一跳转入口（供输入框/按钮/bench 队列共用）。窗口由帧回调显式传入：
/// 裸 App 上下文里 update_in 解析不到 current window（实测）。
fn jump_to(view: &WeakEntity<GraphView>, row: usize, window: &mut Window, cx: &mut gpui_kit::App) {
    let _ = view.update(cx, |gv, cx| gv.jump_to_inner(row, window, cx));
}

/// bench 帧节拍：记录帧间隔并推进状态机。
fn bench_frame_tick(
    view: WeakEntity<GraphView>,
    metrics: SharedMetrics,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    let now = Instant::now();
    {
        let mut m = metrics.lock().unwrap();
        let delta = m
            .frames
            .last()
            .map(|(t, _)| now.duration_since(*t).as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        m.frames.push((now, delta));
    }

    let phase = view
        .read_with(cx, |v, _| v.bench)
        .unwrap_or(BenchPhase::Done);
    match phase {
        BenchPhase::WaitFirstPaint => {
            let has_first = metrics.lock().unwrap().first_batch_ms.is_some();
            if has_first {
                {
                    let mut m = metrics.lock().unwrap();
                    if let Some(t0) = m.t_open {
                        m.first_paint_ms = Some(now.duration_since(t0).as_secs_f64() * 1000.0);
                    }
                }
                let _ = view.update(cx, |v, _| {
                    if v.bench == BenchPhase::WaitFirstPaint {
                        v.bench = BenchPhase::WaitLoaded;
                    }
                });
            }
        }
        // pump 的完结路径会把相位推进到 Scroll。
        BenchPhase::WaitLoaded => {}
        BenchPhase::Scroll => {
            let handle = view
                .read_with(cx, |v, app| {
                    v.list.read(app).scroll_handle().base_handle().clone()
                })
                .ok();
            if let Some(handle) = handle {
                let mut m = metrics.lock().unwrap();
                if m.scroll_frames == 0 {
                    m.scroll_start_frame = m.frames.len().saturating_sub(1);
                }
                // VirtualList/gpui 的滚动 offset 采用负值区间 [-max, 0]。
                let max_y = f32::from(handle.max_offset().y);
                let cur = -f32::from(handle.offset().y);
                let target = (cur + 240.0).min(max_y);
                handle.set_offset(point(px(0.0), px(-target)));
                m.scroll_frames += 1;
                m.scroll_distance_px = target as f64;
                let reached = target >= max_y - 0.5;
                drop(m);
                // 通知列表重绘：让虚拟列表按新 offset 真正重算可视行
                //（等价真实滚轮滚动的每帧工作），帧间隔才反映实际渲染成本。
                let _ = view.update(cx, |v, cx| {
                    v.list.update(cx, |_, cx| cx.notify());
                    cx.notify();
                });
                if reached {
                    let _ = view.update(cx, |v, _| v.bench = BenchPhase::JumpQueue);
                }
            }
        }
        BenchPhase::JumpQueue => {
            // 队列首跳由这里触发；后续跳转在 watch_jump 测量完成后接力。
            let (next, has_pending) = view
                .read_with(cx, |v, _| {
                    (v.jump_queue.first().copied(), v.jump_pending.is_some())
                })
                .unwrap_or((None, true));
            if let Some(row) = next
                && !has_pending
            {
                println!("JUMP dispatch row={row}");
                let _ = view.update(cx, |v, _| {
                    v.jump_queue.remove(0);
                });
                jump_to(&view, row, window, cx);
            }
        }
        BenchPhase::Idle | BenchPhase::Done => {}
    }

    let done = view
        .read_with(cx, |v, _| v.bench == BenchPhase::Done)
        .unwrap_or(true);
    if !done {
        let metrics2 = metrics.clone();
        window.on_next_frame(move |window, cx| bench_frame_tick(view, metrics2, window, cx));
    }
}

impl Render for GraphView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (loaded, max_lanes, refs_len, reuse, selected) = {
            let model = self.model.lock().unwrap();
            (
                model.rows.len(),
                model.max_lanes,
                model.refs.len(),
                model.lane_reuse,
                model.selected,
            )
        };
        let theme = cx.theme();
        let view_weak = cx.weak_entity();
        let refs_list: Vec<AnyElement> = {
            let model = self.model.lock().unwrap();
            model
                .refs
                .iter()
                .map(|r| {
                    let label = if r.is_head {
                        format!("* {}", r.name)
                    } else {
                        match r.kind {
                            RefKind::LocalBranch => format!("b {}", r.name),
                            RefKind::RemoteBranch => format!("r {}", r.name),
                            RefKind::Tag => format!("t {}", r.name),
                        }
                    };
                    let row = r.row;
                    let view = view_weak.clone();
                    Button::new(gpui_kit::ElementId::Name(SharedString::from(format!(
                        "ref-{}-{}",
                        r.row, r.name
                    ))))
                    .label(label)
                    .on_click(move |_ev, window, cx| {
                        println!("JUMP request ref row={row}");
                        jump_to(&view, row, window, cx);
                    })
                    .into_any_element()
                })
                .collect()
        };

        let status = format!(
            "已加载 {loaded} 条 · 泳道峰值 {max_lanes} · 泳道复用 {reuse} · 装饰 {refs_len} · 选中 {selected:?}"
        );

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.0))
                    .text_color(rgb(0x8a9299))
                    .child(SharedString::from(status)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .w(px(180.0))
                            .flex_none()
                            .h_full()
                            .border_r_1()
                            .border_color(rgb(0x333a46))
                            .px_2()
                            .py_1()
                            .gap_1()
                            .overflow_hidden()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0x8a9299))
                                    .child(SharedString::from("分支 / 标签（点击跳转）")),
                            )
                            .children(refs_list),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .p_2()
                            .gap_2()
                            .child(Input::new(&self.input))
                            .child(div().flex_1().min_h_0().child(List::new(&self.list))),
                    ),
            )
    }
}

fn main() {
    let args = parse_args();
    println!(
        "ui-graph repo={} max_count={} bench={}",
        args.repo.display(),
        args.max_count,
        args.bench
    );
    let metrics: SharedMetrics = Arc::new(Mutex::new(Metrics::default()));
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(Bounds {
                    origin: point(px(40.0), px(40.0)),
                    size: size(px(1400.0), px(900.0)),
                })),
                ..Default::default()
            };
            let m = metrics.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| GraphView::new(&args, m, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
