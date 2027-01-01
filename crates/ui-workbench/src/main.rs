//! ui-workbench 可执行入口（issue #16）：
//! CLI（多仓库路径 + `--state-dir`）→ Workbench 窗口。
//!
//! 用法：
//! ```text
//! ui-workbench [--state-dir <dir>] [repo1 repo2 ...]
//! ```
//! - 位置参数：要打开的仓库路径（可多个，一个仓库一个标签）；
//! - `--state-dir <dir>`：布局 JSON 存放目录（默认平台应用数据目录下的
//!   `bosk/`，见 `state::default_state_dir`）；测试与临时验证用。

use std::path::PathBuf;

use gpui_kit::{AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, point, px, size};
use ui_workbench::{
    LayoutStore, SettingsGlobal, SettingsStore, WINDOW_TITLE, WorkbenchView, default_state_dir,
    preferences_key_bindings, register_workbench_panels, tab_action_bindings,
};

struct Cli {
    repos: Vec<PathBuf>,
    state_dir: Option<PathBuf>,
}

fn parse_cli() -> Cli {
    let mut cli = Cli {
        repos: Vec::new(),
        state_dir: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--state-dir" => {
                if let Some(dir) = it.next() {
                    cli.state_dir = Some(PathBuf::from(dir));
                }
            }
            other => cli.repos.push(PathBuf::from(other)),
        }
    }
    cli
}

fn main() {
    let cli = parse_cli();
    let state_dir = match cli.state_dir {
        Some(dir) => dir,
        // 拿不到应用数据目录时退回临时目录，保持持久化可用、可观察。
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
    let settings_store = match SettingsStore::open(&state_dir, cli.repos.first().cloned()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("ui-workbench: load settings failed, using defaults: {err}");
            SettingsStore::new(&state_dir, cli.repos.first().cloned())
        }
    };
    // remember_tabs 已接入布局持久化：关闭后本次启动不恢复标签。
    if !settings_store.resolve().general.remember_tabs {
        saved = None;
    }
    println!(
        "ui-workbench: repos={:?} state_dir={}",
        cli.repos,
        layout_store.dir().display()
    );

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.bind_keys(tab_action_bindings());
            cx.bind_keys(preferences_key_bindings());
            register_workbench_panels(cx);
            cx.set_global(SettingsGlobal { store: settings_store });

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
            let repos = cli.repos;
            let saved = saved.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                // 窗口根用 Root 包一层：对话框层（Preferences）挂在 Root 上。
                let view = cx.new(|cx| WorkbenchView::new(layout_store, repos, saved, window, cx));
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
