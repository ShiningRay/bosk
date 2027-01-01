//! ui-workbench 可执行入口（issue #16）：
//! CLI（多仓库路径 + `--state-dir`）→ Workbench 窗口。
//!
//! 用法：
//! ```text
//! ui-workbench [--state-dir <dir>] [--bench [--count N] [--repo <path>]] [repo1 repo2 ...]
//! ```
//! - 位置参数：要打开的仓库路径（可多个，一个仓库一个标签）；
//! - `--state-dir <dir>`：布局 JSON 存放目录（默认平台应用数据目录下的
//!   `bosk/`，见 `state::default_state_dir`）；测试与临时验证用；
//! - `--bench`：issue #18 实测模式——单仓库标签 + 脚本化实测（首屏/滚动
//!   p99/跳转延迟），BENCH 行打印到 stdout；RSS 由外部 Get-Process 采样
//!   （见报告，不在进程内采）。`--count N` 覆盖加载窗口上限（默认 10 万），
//!   `--repo <path>` 覆盖基准仓库（默认 repo-1m）。报告打印后 2.5s 自动关窗。

use std::path::PathBuf;

use gpui_kit::{AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, point, px, size};
use ui_workbench::{
    BenchRun, COMMIT_GRAPH_WINDOW, LayoutStore, SettingsGlobal, SettingsStore, WINDOW_TITLE,
    WorkbenchView, default_state_dir, preferences_key_bindings, register_workbench_panels,
    tab_action_bindings,
};

/// bench 默认基准仓库（issue #18：repo-1m 合成基准仓，1,000,000 commits）。
const BENCH_DEFAULT_REPO: &str = r"C:\Users\ShiningRay\bench-fixtures\repo-1m";

struct Cli {
    repos: Vec<PathBuf>,
    state_dir: Option<PathBuf>,
    bench: bool,
    bench_count: usize,
    bench_repo: Option<PathBuf>,
}

fn parse_cli() -> Cli {
    let mut cli = Cli {
        repos: Vec::new(),
        state_dir: None,
        bench: false,
        bench_count: COMMIT_GRAPH_WINDOW,
        bench_repo: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--state-dir" => {
                if let Some(dir) = it.next() {
                    cli.state_dir = Some(PathBuf::from(dir));
                }
            }
            "--bench" => cli.bench = true,
            "--count" => {
                if let Some(v) = it.next() {
                    cli.bench_count = v.parse().expect("--count N");
                }
            }
            "--repo" => {
                if let Some(v) = it.next() {
                    cli.bench_repo = Some(PathBuf::from(v));
                }
            }
            other => cli.repos.push(PathBuf::from(other)),
        }
    }
    cli
}

fn main() {
    let cli = parse_cli();
    let bench_repo = cli.bench_repo.clone().unwrap_or_else(|| PathBuf::from(BENCH_DEFAULT_REPO));
    let repos = if cli.bench {
        // bench：单仓库标签（首屏/滚动/跳转实测，§6.4 预算口径）。
        vec![bench_repo]
    } else {
        cli.repos
    };
    let state_dir = match cli.state_dir {
        Some(dir) => dir,
        // 拿不到应用数据目录时退回临时目录，保持持久化可用、可观察。
        // bench 默认用一次性临时目录：不读用户已存布局（保证默认装配），
        // 也不污染真实布局文件。
        None if cli.bench => std::env::temp_dir().join(format!(
            "bosk-workbench-bench-{}",
            std::process::id()
        )),
        None => default_state_dir().unwrap_or_else(|| std::env::temp_dir().join("bosk-workbench")),
    };
    let layout_store = LayoutStore::new(&state_dir);
    let mut saved = match layout_store.load() {
        Ok(state) => state,
        Err(err) => {
            eprintln!("ui-workbench: load layout failed, using defaults: {err}");
            None
        }
    };
    // 分层设置：内置默认 ← 用户 settings.json ← 仓库级覆盖（.git/bosk-settings.json）。
    let settings_store = match SettingsStore::open(&state_dir, repos.first().cloned()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("ui-workbench: load settings failed, using defaults: {err}");
            SettingsStore::new(&state_dir, repos.first().cloned())
        }
    };
    // remember_tabs 已接入布局持久化：关闭后本次启动不恢复标签。
    if !settings_store.resolve().general.remember_tabs {
        saved = None;
    }
    if cli.bench {
        saved = None; // bench 永远默认装配
    }
    println!(
        "ui-workbench: repos={:?} state_dir={} bench={} bench_count={}",
        repos,
        layout_store.dir().display(),
        cli.bench,
        cli.bench_count,
    );

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.bind_keys(tab_action_bindings());
            cx.bind_keys(preferences_key_bindings());
            register_workbench_panels(cx);
            cx.set_global(SettingsGlobal { store: settings_store });
            if cli.bench {
                cx.set_global(BenchRun { max_count: cli.bench_count });
            }

            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(40.0), px(40.0)),
                    size: size(px(1400.0), px(900.0)),
                })),
                ..Default::default()
            };
            let repos = repos;
            let saved = saved.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                // 窗口根用 Root 包一层：对话框层（Preferences）挂在 Root 上。
                let view = cx.new(|cx| WorkbenchView::new(layout_store, repos, saved, window, cx));
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
