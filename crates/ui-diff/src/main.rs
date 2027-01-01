//! ui-diff — Bosk Phase 0 Day 3–5 切片 2/3 的独立 bin。
//!
//! 用 GPUI Kit `Diff` 组件加载 2,000 / 50,000 行 patch（含中文注释、
//! 长行、CJK 混排），支持 Split/Unified 切换、折叠展开与滚动；
//! `--repo` 时提供最小「行选区 → `git apply --cached`」暂存按钮，
//! 并用真实 `git diff --cached` 验证选区逐字一致（docs/plan.md §7）。
//!
//! 用法（详见 crates/ui-diff/README.md）：
//! ```text
//! ui-diff --sample 2k|50k [--seed N] [--patch-file P] [--repo DIR]
//!         [--mode split|unified] [--auto-stage A-B] [--auto-bench]
//!         [--measure-ms N] [--quit-after-ms N] [--log P]
//! ```

mod sample;
mod verify;
mod view;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::diff::{DiffFile, DiffMode};
use gpui_kit::{
    AppContext as _, SharedString, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions,
    point, px, size,
};
use view::{DiffDemo, Logger};

struct Args {
    sample: String,
    seed: u64,
    patch_file: Option<PathBuf>,
    repo: Option<PathBuf>,
    mode: DiffMode,
    auto_stage: Option<(u32, u32)>,
    auto_bench: bool,
    measure_ms: u64,
    quit_after: Option<Duration>,
    log: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        sample: "2k".into(),
        seed: 42,
        patch_file: None,
        repo: None,
        mode: DiffMode::Unified,
        auto_stage: None,
        auto_bench: false,
        measure_ms: 5_000,
        quit_after: None,
        log: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} 需要一个参数"));
        match flag.as_str() {
            "--sample" => args.sample = value()?,
            "--seed" => args.seed = value()?.parse().map_err(|_| "--seed 需要整数")?,
            "--patch-file" => args.patch_file = Some(PathBuf::from(value()?)),
            "--repo" => args.repo = Some(PathBuf::from(value()?)),
            "--mode" => {
                args.mode = match value()?.as_str() {
                    "split" => DiffMode::Split,
                    "unified" => DiffMode::Unified,
                    other => return Err(format!("未知 --mode：{other}（split|unified）")),
                }
            }
            "--auto-stage" => {
                let v = value()?;
                let (a, b) = v.split_once('-').ok_or("--auto-stage 形如 5-7")?;
                args.auto_stage = Some((
                    a.parse().map_err(|_| "--auto-stage 需要整数范围")?,
                    b.parse().map_err(|_| "--auto-stage 需要整数范围")?,
                ));
            }
            "--auto-bench" => args.auto_bench = true,
            "--measure-ms" => {
                args.measure_ms = value()?.parse().map_err(|_| "--measure-ms 需要整数")?
            }
            "--quit-after-ms" => {
                let ms: u64 = value()?.parse().map_err(|_| "--quit-after-ms 需要整数")?;
                args.quit_after = Some(Duration::from_millis(ms));
            }
            "--log" => args.log = Some(PathBuf::from(value()?)),
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("未知参数：{other}")),
        }
    }
    if args.auto_stage.is_some() && args.repo.is_none() {
        return Err("--auto-stage 需要 --repo".into());
    }
    Ok(args)
}

fn print_help() {
    println!(
        "ui-diff — Bosk Phase 0 Diff 视图切片\n\
         用法：ui-diff --sample 2k|50k [--seed N] [--patch-file P] [--repo DIR]\n\
         \x20    [--mode split|unified] [--auto-stage A-B] [--auto-bench]\n\
         \x20    [--measure-ms N] [--quit-after-ms N] [--log P]"
    );
}

/// 按参数准备 patch 文本与来源标签；同时完成两次解析并计时。
/// 已解析完成的 patch 与两侧解析产物。
type PreparedPatch = (Arc<str>, String, Vec<DiffFile>, Vec<diff_core::FilePatch>);

fn prepare_patch(args: &Args, log: &Logger) -> Result<PreparedPatch, String> {
    let t0 = Instant::now();
    let (text, label) = if let Some(path) = &args.patch_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        (
            text,
            format!(
                "文件 {}（{} 字节）",
                path.display(),
                std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
            ),
        )
    } else if let Some(repo) = &args.repo {
        // --repo 且未给 --patch-file：patch 取自该仓库的 git diff
        // （暂存演示的正确数据源，patch 与 index 严格对应）。
        let text = diff_core::gitcli::git_text(
            repo,
            &["-c", "core.autocrlf=false", "diff", "--unified=3"],
        )
        .map_err(|e| format!("读取仓库 diff 失败：{e}"))?;
        let files = text.matches("diff --git ").count();
        (
            text,
            format!("仓库工作区 diff {}（{files} 个文件）", repo.display()),
        )
    } else {
        let target = match args.sample.as_str() {
            "2k" | "2000" => 2_000,
            "50k" | "50000" => 50_000,
            other => return Err(format!("未知 --sample：{other}（2k|50k）")),
        };
        let (text, actual) = sample::generate_patch(target, args.seed);
        (
            text,
            format!(
                "合成样本 {target} 行目标 / 实际 {actual} 行 patch（seed {}）",
                args.seed
            ),
        )
    };

    let gpui_t = Instant::now();
    let files = DiffFile::parse(&text).map_err(|e| format!("gpui-kit 解析失败：{e}"))?;
    let core_t = Instant::now();
    let parsed = diff_core::parse_patch(&text).map_err(|e| format!("diff-core 解析失败：{e}"))?;
    let parse_done = t0.elapsed();
    log.log(
        "prepare",
        &format!(
            "{label}\ngpui-kit parse: {:.1} ms\ndiff-core parse: {:.1} ms\ntotal prepare: {:.1} ms\nhunks: {}",
            core_t.duration_since(gpui_t).as_secs_f64() * 1000.0,
            (parse_done - (gpui_t - t0)).as_secs_f64() * 1000.0,
            parse_done.as_secs_f64() * 1000.0,
            parsed.iter().map(|f| f.hunks.len()).sum::<usize>(),
        ),
    );
    Ok((Arc::from(text.as_str()), label, files, parsed))
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("参数错误：{e}");
            print_help();
            std::process::exit(2);
        }
    };
    let started_all = Instant::now();
    let log = Logger::new(args.log.clone().unwrap_or_else(default_log_path));
    log.log(
        "session",
        &format!(
            "ui-diff starting\npid={}\nsample={} patch_file={:?} repo={:?} mode={:?} auto_stage={:?} auto_bench={} measure_ms={} quit_after_ms={:?}",
            std::process::id(),
            args.sample,
            args.patch_file,
            args.repo,
            args.mode,
            args.auto_stage,
            args.auto_bench,
            args.measure_ms,
            args.quit_after.map(|d| d.as_millis()),
        ),
    );
    if let Some(repo) = &args.repo {
        match diff_core::gitcli::git_text(repo, &["rev-parse", "--is-inside-work-tree"]) {
            Ok(t) if t.trim() == "true" => {}
            Ok(t) => {
                eprintln!("--repo 不是 git 工作树（got {t:?}）");
                std::process::exit(2);
            }
            Err(e) => {
                eprintln!("--repo 校验失败：{e}");
                std::process::exit(2);
            }
        }
        log.log("repo", &format!("repo ready: {}", repo.display()));
    }

    let (patch_text, label, gpui_files, parsed) = match prepare_patch(&args, &log) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    log.log(
        "startup",
        &format!(
            "pre-window startup: {:.1} ms",
            started_all.elapsed().as_secs_f64() * 1000.0
        ),
    );

    let title: SharedString = format!("Bosk ui-diff — {label}").into();
    let repo = args.repo.clone();
    let mode = args.mode;
    let auto_stage = args.auto_stage;
    let auto_bench = args.auto_bench;
    let quit_after = args.quit_after;
    let measure_ms = args.measure_ms;
    let log_for_view = log.clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(title),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(gpui_kit::Bounds {
                    origin: point(px(60.), px(60.)),
                    size: size(px(1560.), px(980.)),
                })),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    DiffDemo::new(
                        patch_text,
                        gpui_files,
                        parsed,
                        label,
                        repo,
                        mode,
                        auto_stage,
                        auto_bench,
                        quit_after,
                        measure_ms,
                        log_for_view,
                        window,
                        cx,
                    )
                })
            })
            .detach_and_log_err(cx);
        });
}

fn default_log_path() -> PathBuf {
    let dir = std::env::temp_dir().join("bosk-ui-diff");
    dir.join(format!("session-{}.log", std::process::id()))
}

/// 仓库参数的规范化辅助（供 --repo 相对路径场景）。
#[allow(dead_code)]
fn normalize_repo(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
