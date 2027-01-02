//! 实测执行器：调用各 bench 模式（子进程 argv 数组）、解析输出、外部 RSS 采样、
//! 50k 脏区 watcher 合并刷新压测、可选静置 RSS 采样，并输出报告文件。

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use watcher::RepoWatcher;

use crate::bench_parse::{BenchOutput, parse_verify};
use crate::config::{Budget, Direction, LimitSpec, Platform};
use crate::fixture::{
    default_fixtures_dir, ensure_small_fixtures, fixture_generation_hint, looks_like_git_repo,
};
use crate::report::{
    FixtureSummary, Policy, Report, RunRecord, Sample, evaluate, now_utc_string, report_to_json,
    report_to_markdown,
};
use crate::rss;
use crate::stats::median;

pub const SUITE_NAMES: &[&str] = &["graph", "diff", "status", "watcher", "uigraph", "soak"];

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub fixtures_dir: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub repo_1m: Option<PathBuf>,
    pub dirty_50k: Option<PathBuf>,
    pub workbench_bin: Option<PathBuf>,
    pub uigraph_bin: Option<PathBuf>,
    pub report_dir: Option<PathBuf>,
    pub sets: Vec<(String, String)>,
    pub limits: Vec<(String, String)>,
    pub warn_only: bool,
    pub ci: bool,
    pub relax: Option<f64>,
    pub cold_runs: Option<u32>,
    pub soak_seconds: Option<u64>,
    pub suites: Option<String>,
    pub generate_small: bool,
    pub regenerate_small: bool,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub report: Report,
    pub markdown: String,
    pub json: String,
    pub markdown_path: PathBuf,
    pub json_path: PathBuf,
}

/// 解析 suite 列表：逗号/空白分隔；`all`/`none` 支持；未指定用默认（全部）。
pub fn resolve_suites(raw: Option<&str>) -> Result<Vec<String>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(SUITE_NAMES.iter().map(|s| s.to_string()).collect());
    };
    let mut out = Vec::new();
    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        match token.as_str() {
            "all" => {
                for name in SUITE_NAMES {
                    if !out.iter().any(|s| s == name) {
                        out.push((*name).to_string());
                    }
                }
            }
            "none" => {
                // none 与其他项混用时以明确列出的项为准；单写 none 表示全跳过。
                if raw.eq_ignore_ascii_case("none") {
                    return Ok(Vec::new());
                }
            }
            name if SUITE_NAMES.contains(&name) => {
                if !out.iter().any(|s| s == name) {
                    out.push(name.to_string());
                }
            }
            other => {
                return Err(format!(
                    "未知 suite: {other}（可选: {} 或 all / none）",
                    SUITE_NAMES.join(", ")
                ));
            }
        }
    }
    Ok(out)
}

pub fn build_workbench_graph_args(repo: &Path, count: usize) -> Vec<String> {
    vec![
        "--bench".to_string(),
        "--repo".to_string(),
        repo.display().to_string(),
        "--count".to_string(),
        count.to_string(),
    ]
}

pub fn build_diff_bench_args() -> Vec<String> {
    vec!["--diff-bench".to_string()]
}

pub fn build_status_bench_args(repo: &Path) -> Vec<String> {
    vec![
        "--status-bench".to_string(),
        "--repo".to_string(),
        repo.display().to_string(),
    ]
}

pub fn build_uigraph_args(repo: &Path, count: usize) -> Vec<String> {
    vec![
        repo.display().to_string(),
        "--count".to_string(),
        count.to_string(),
        "--bench".to_string(),
        "--verify".to_string(),
    ]
}

pub fn build_soak_args(repo: &Path, state_dir: &Path) -> Vec<String> {
    vec![
        "--state-dir".to_string(),
        state_dir.display().to_string(),
        repo.display().to_string(),
    ]
}

#[derive(Debug, Clone)]
pub struct RunOpts {
    pub timeout: Duration,
    pub rss_interval: Duration,
    pub stop_marker: Option<String>,
    pub done_grace: Duration,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub killed_after_done: bool,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: f64,
    pub peak_rss_bytes: Option<u64>,
}

impl RunResult {
    pub fn natural_success(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }
}

/// 运行子进程（argv 数组，无 shell），同时：读 stdout/stderr、外部采样 RSS、
/// 识别 done 标记后宽限一段时间结束（ui-graph 不会自动关窗；ui-workbench hold 供采样）。
pub fn run_command(program: &Path, args: &[String], opts: &RunOpts) -> Result<RunResult, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", program.display()))?;
    let pid = child.id();
    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut readers = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        let buf = Arc::clone(&stdout_buf);
        readers.push(thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = buf.lock() {
                            guard.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
        }));
    }
    if let Some(mut pipe) = child.stderr.take() {
        let buf = Arc::clone(&stderr_buf);
        readers.push(thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = buf.lock() {
                            guard.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
        }));
    }

    let start = Instant::now();
    let deadline = start + opts.timeout;
    let mut peak_rss: Option<u64> = None;
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut killed_after_done = false;
    let mut last_sample: Option<Instant> = None;
    let mut marker_seen_at: Option<Instant> = None;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                for handle in readers {
                    let _ = handle.join();
                }
                return Err(format!("等待 {} 失败: {err}", program.display()));
            }
        }
        let now = Instant::now();
        if last_sample.is_none_or(|t| now.duration_since(t) >= opts.rss_interval) {
            if let Some(bytes) = rss::sample_rss_bytes(pid) {
                peak_rss = Some(peak_rss.map_or(bytes, |prev| prev.max(bytes)));
            }
            last_sample = Some(now);
        }
        if let Some(marker) = opts.stop_marker.as_deref() {
            if marker_seen_at.is_none() && stdout_contains_line(&stdout_buf, marker) {
                marker_seen_at = Some(now);
            }
            if let Some(seen_at) = marker_seen_at
                && now.duration_since(seen_at) >= opts.done_grace
            {
                let _ = child.kill();
                let _ = child.wait();
                killed_after_done = true;
                break;
            }
        }
        if now >= deadline {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    for handle in readers {
        let _ = handle.join();
    }
    let stdout = {
        let guard = stdout_buf
            .lock()
            .map_err(|_| "stdout 缓冲锁损坏".to_string())?;
        String::from_utf8_lossy(&guard).into_owned()
    };
    let stderr = {
        let guard = stderr_buf
            .lock()
            .map_err(|_| "stderr 缓冲锁损坏".to_string())?;
        String::from_utf8_lossy(&guard).into_owned()
    };
    Ok(RunResult {
        exit_code,
        timed_out,
        killed_after_done,
        stdout,
        stderr,
        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
        peak_rss_bytes: peak_rss,
    })
}

fn stdout_contains_line(buf: &Arc<Mutex<Vec<u8>>>, marker: &str) -> bool {
    let Ok(guard) = buf.lock() else {
        return false;
    };
    String::from_utf8_lossy(&guard)
        .lines()
        .any(|line| line.trim() == marker)
}

fn exe_name(base: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

/// 定位被测二进制：显式参数 > 环境变量 > perf-gate 同目录 > workspace target/{release,debug}。
pub fn resolve_binary(
    explicit: Option<&Path>,
    env_key: &str,
    base_name: &str,
) -> Result<Option<PathBuf>, String> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(Some(path.to_path_buf()));
        }
        return Err(format!(
            "指定的 {base_name} 二进制不存在: {}",
            path.display()
        ));
    }
    if let Ok(raw) = std::env::var(env_key)
        && !raw.trim().is_empty()
    {
        let path = PathBuf::from(raw.trim());
        if path.is_file() {
            return Ok(Some(path));
        }
        return Err(format!(
            "环境变量 {env_key} 指向的二进制不存在: {}",
            path.display()
        ));
    }
    let exe = exe_name(base_name);
    let mut candidates = Vec::new();
    if let Ok(current) = std::env::current_exe()
        && let Some(dir) = current.parent()
    {
        candidates.push(dir.join(&exe));
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest_dir.parent().and_then(|p| p.parent()) {
        candidates.push(root.join("target").join("release").join(&exe));
        candidates.push(root.join("target").join("debug").join(&exe));
    }
    candidates.push(PathBuf::from("target").join("release").join(&exe));
    candidates.push(PathBuf::from("target").join("debug").join(&exe));
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out.replace(['\r', '\n'], " ")
}

fn bytes_to_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn fmt_opt_num(value: Option<f64>) -> String {
    match value {
        Some(v) if (v - v.round()).abs() < 1e-9 => format!("{v:.0}"),
        Some(v) => format!("{v:.2}"),
        None => "—".to_string(),
    }
}

#[derive(Debug, Default)]
struct PeakTracker {
    bytes: Option<u64>,
    source: String,
}

impl PeakTracker {
    fn update(&mut self, bytes: Option<u64>, source: &str) {
        let Some(bytes) = bytes else {
            return;
        };
        if self.bytes.is_none_or(|prev| bytes > prev) {
            self.bytes = Some(bytes);
            self.source = source.to_string();
        }
    }
}

fn failure_detail(res: &RunResult, parsed: &BenchOutput) -> String {
    let mut parts = Vec::new();
    if res.timed_out {
        parts.push("超时被终止".to_string());
    }
    if let Some(code) = res.exit_code
        && code != 0
    {
        parts.push(format!("exit={code}"));
    }
    if !parsed.done {
        parts.push("输出缺少 done 标记".to_string());
    }
    let stderr = res.stderr.trim();
    if !stderr.is_empty() {
        parts.push(format!("stderr={}", truncate_chars(stderr, 240)));
    }
    let stdout = res.stdout.trim();
    if parts.is_empty() && !stdout.is_empty() {
        parts.push(format!("stdout={}", truncate_chars(stdout, 240)));
    }
    if parts.is_empty() {
        "未知失败".to_string()
    } else {
        parts.join("；")
    }
}

fn record_from_run(
    suite: &str,
    mode: &str,
    argv: &[String],
    res: &RunResult,
    parsed: &BenchOutput,
    success: bool,
) -> RunRecord {
    RunRecord {
        suite: suite.to_string(),
        mode: mode.to_string(),
        argv: argv.to_vec(),
        exit_code: res.exit_code,
        success,
        timed_out: res.timed_out,
        killed_after_done: res.killed_after_done,
        duration_ms: res.duration_ms,
        peak_rss_mb: res.peak_rss_bytes.map(bytes_to_mb),
        done_marker: parsed.done,
        error: if success {
            None
        } else {
            Some(failure_detail(res, parsed))
        },
        metrics: parsed.flat_numbers(),
        flags: parsed.flat_texts(),
    }
}

fn spawn_error_record(suite: &str, mode: &str, argv: &[String], err: String) -> RunRecord {
    RunRecord {
        suite: suite.to_string(),
        mode: mode.to_string(),
        argv: argv.to_vec(),
        exit_code: None,
        success: false,
        error: Some(err),
        ..Default::default()
    }
}

fn value_detail(prefix: &str, values: &[f64], unit: &str) -> String {
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!(
        "{prefix}；中位数 n={}，范围 {:.2}–{:.2} {unit}",
        values.len(),
        min,
        max
    )
}

#[allow(clippy::too_many_arguments)]
fn median_sample(
    key: &str,
    label: &str,
    unit: &str,
    limit_key: &str,
    source: &str,
    values: &[f64],
    prefix: &str,
    missing_reason: &str,
) -> Sample {
    match median(values) {
        Some(value) => Sample::measured(
            key,
            label,
            unit,
            value,
            limit_key,
            source,
            &value_detail(prefix, values, unit),
        ),
        None => Sample::missing(key, label, unit, limit_key, source, missing_reason),
    }
}

#[allow(clippy::too_many_arguments)]
fn single_sample(
    key: &str,
    label: &str,
    unit: &str,
    limit_key: &str,
    source: &str,
    value: Option<f64>,
    detail: &str,
    missing_reason: &str,
) -> Sample {
    match value {
        Some(value) => Sample::measured(key, label, unit, value, limit_key, source, detail),
        None => Sample::missing(key, label, unit, limit_key, source, missing_reason),
    }
}

fn info_if_present(
    samples: &mut Vec<Sample>,
    key: &str,
    label: &str,
    unit: &str,
    source: &str,
    value: Option<f64>,
    detail: &str,
) {
    if let Some(value) = value {
        samples.push(Sample::info(key, label, unit, value, source, detail));
    }
}

struct Gate<'a> {
    budget: &'a Budget,
    platform: Platform,
    repo_path: &'a Path,
    dirty_path: &'a Path,
    repo_exists: bool,
    dirty_exists: bool,
    workbench_bin: Option<&'a Path>,
    uigraph_bin: Option<&'a Path>,
    small_mode: bool,
    samples: Vec<Sample>,
    runs: Vec<RunRecord>,
    peak: PeakTracker,
}

impl<'a> Gate<'a> {
    fn run_opts(&self, stop_marker: &str, done_grace_ms: u64) -> RunOpts {
        RunOpts {
            timeout: Duration::from_secs(self.budget.general.process_timeout_seconds),
            rss_interval: Duration::from_millis(self.budget.general.rss_sample_interval_ms),
            stop_marker: Some(stop_marker.to_string()),
            done_grace: Duration::from_millis(done_grace_ms),
        }
    }

    fn fixture_suffix(&self, repo: &Path) -> String {
        if self.small_mode {
            format!("小型合成夹具 {}", repo.display())
        } else {
            format!("夹具 {}", repo.display())
        }
    }

    fn run_graph(&mut self) {
        let src = "ui-workbench --bench";
        let expected = self.budget.general.cold_runs as usize;
        if !self.repo_exists {
            self.push_graph_skipped("repo-1m 夹具缺失");
            return;
        }
        if self.workbench_bin.is_none() {
            self.push_graph_skipped(
                "未找到 ui-workbench 可执行文件（cargo build --release -p ui-workbench）",
            );
            return;
        }
        let bin = self.workbench_bin.expect("checked above");
        let mut successes: Vec<BenchOutput> = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        for attempt in 0..expected {
            let argv =
                build_workbench_graph_args(self.repo_path, self.budget.general.graph_max_count);
            let opts = self.run_opts("BENCH done", 500);
            let mode = format!("bench 冷启动 {}/{}", attempt + 1, expected);
            match run_command(bin, &argv, &opts) {
                Ok(res) => {
                    let parsed = BenchOutput::parse(&res.stdout, "BENCH");
                    let success = !res.timed_out
                        && (res.natural_success() || res.killed_after_done)
                        && parsed.done;
                    self.peak.update(
                        res.peak_rss_bytes,
                        &format!("ui-workbench --bench run {}", attempt + 1),
                    );
                    let record = record_from_run("graph", &mode, &argv, &res, &parsed, success);
                    if success {
                        successes.push(parsed);
                    } else {
                        failures.push(failure_detail(&res, &parsed));
                    }
                    self.runs.push(record);
                }
                Err(err) => {
                    failures.push(err.clone());
                    self.runs
                        .push(spawn_error_record("graph", &mode, &argv, err));
                }
            }
        }
        let ok = successes.len();
        let fail_text = if failures.is_empty() {
            String::new()
        } else {
            format!("；失败：{}", truncate_chars(&failures.join(" | "), 360))
        };
        let run_detail = format!("成功 {ok}/{expected} 次{fail_text}");
        self.samples.push(
            Sample::measured(
                "graph_runs",
                "ui-workbench --bench 成功次数（冷启动重复采样）",
                "runs",
                ok as f64,
                "",
                src,
                &format!("期望 {expected} 次{fail_text}"),
            )
            .with_inline_limit(LimitSpec {
                value: expected as f64,
                direction: Direction::Min,
            }),
        );
        if expected == 0 {
            self.push_graph_skipped("cold_runs 为 0");
            return;
        }
        let mut first_paint = Vec::new();
        let mut first_batch = Vec::new();
        let mut load = Vec::new();
        let mut fps = Vec::new();
        let mut p99 = Vec::new();
        let mut jumps = Vec::new();
        let mut loaded_rows_max = 0.0f64;
        for parsed in &successes {
            if let Some(v) = parsed.last("first_paint_ms") {
                first_paint.push(v);
            }
            if let Some(v) = parsed.last("first_batch_ms") {
                first_batch.push(v);
            }
            if let Some(v) = parsed.last("load_ms") {
                load.push(v);
            }
            if let Some(v) = parsed.last("scroll_fps_median_est") {
                fps.push(v);
            }
            if let Some(v) = parsed.last("scroll_frame_p99_ms") {
                p99.push(v);
            }
            jumps.extend_from_slice(parsed.all("latency_ms"));
            if let Some(v) = parsed.last("loaded_rows") {
                loaded_rows_max = loaded_rows_max.max(v);
            }
        }
        let missing_reason = format!("graph bench 未产出有效指标：{run_detail}");
        let anchor_note = format!(
            "{}；loaded_rows={}；锚点=bench 内置 first_paint_ms（RepoSession 创建→首帧提交行上屏），进程加载器前置时间不在内置埋点内",
            self.fixture_suffix(self.repo_path),
            loaded_rows_max
        );
        let fp_detail = format!("{run_detail}；{anchor_note}");
        // §6.4 冷启动：按平台阈值（mac <=250 / win <=450 / linux <=400）。
        self.samples.push(match median(&first_paint) {
            Some(value) => Sample::measured(
                "cold_start_ms",
                &format!(
                    "冷启动到首屏（{}，{} 次中位数）",
                    self.platform.as_str(),
                    expected
                ),
                "ms",
                value,
                self.platform.cold_start_limit_key(),
                src,
                &format!(
                    "{run_detail}；{}",
                    value_detail(&anchor_note, &first_paint, "ms")
                ),
            )
            .with_target_note(self.platform.as_str()),
            None => Sample::missing(
                "cold_start_ms",
                &format!(
                    "冷启动到首屏（{}，{} 次中位数）",
                    self.platform.as_str(),
                    expected
                ),
                "ms",
                self.platform.cold_start_limit_key(),
                src,
                &missing_reason,
            )
            .with_target_note(self.platform.as_str()),
        });
        self.samples.push(median_sample(
            "graph_first_paint_ms",
            "10 万提交仓首屏 Commit Graph 可见（中位数）",
            "ms",
            "graph_first_paint_ms",
            src,
            &first_paint,
            &fp_detail,
            &missing_reason,
        ));
        self.samples.push(median_sample(
            "graph_scroll_fps",
            "历史列表滚动帧率（≥110 FPS 目标，中位数）",
            "fps",
            "scroll_fps_min",
            src,
            &fps,
            &format!("{run_detail}；{anchor_note}"),
            &missing_reason,
        ));
        self.samples.push(median_sample(
            "graph_scroll_p99_ms",
            "滚动帧耗时 p99（<16 ms 目标，中位数）",
            "ms",
            "scroll_p99_ms",
            src,
            &p99,
            &format!("{run_detail}；{anchor_note}"),
            &missing_reason,
        ));
        info_if_present(
            &mut self.samples,
            "graph_load_ms",
            "Commit Graph 后台加载完成（信息）",
            "ms",
            src,
            median(&load),
            &run_detail,
        );
        info_if_present(
            &mut self.samples,
            "graph_first_batch_ms",
            "首屏前首批数据到达（信息）",
            "ms",
            src,
            median(&first_batch),
            &run_detail,
        );
        info_if_present(
            &mut self.samples,
            "graph_jump_ms",
            "hash/分支跳转延迟中位数（信息）",
            "ms",
            src,
            median(&jumps),
            &run_detail,
        );
    }

    fn push_graph_skipped(&mut self, reason: &str) {
        let src = "ui-workbench --bench";
        let expected = self.budget.general.cold_runs as usize;
        self.samples.push(
            Sample::skipped(
                "cold_start_ms",
                &format!(
                    "冷启动到首屏（{}，{} 次中位数）",
                    self.platform.as_str(),
                    expected
                ),
                "ms",
                self.platform.cold_start_limit_key(),
                src,
                reason,
            )
            .with_target_note(self.platform.as_str()),
        );
        self.samples.push(Sample::skipped(
            "graph_first_paint_ms",
            "10 万提交仓首屏 Commit Graph 可见（中位数）",
            "ms",
            "graph_first_paint_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "graph_scroll_fps",
            "历史列表滚动帧率（≥110 FPS 目标，中位数）",
            "fps",
            "scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "graph_scroll_p99_ms",
            "滚动帧耗时 p99（<16 ms 目标，中位数）",
            "ms",
            "scroll_p99_ms",
            src,
            reason,
        ));
    }

    fn run_diff(&mut self) {
        let src = "ui-workbench --diff-bench";
        let Some(bin) = self.workbench_bin else {
            self.push_diff_skipped(
                "未找到 ui-workbench 可执行文件（cargo build --release -p ui-workbench）",
            );
            return;
        };
        let argv = build_diff_bench_args();
        let opts = self.run_opts("DIFFBENCH done", 500);
        match run_command(bin, &argv, &opts) {
            Ok(res) => {
                let parsed = BenchOutput::parse(&res.stdout, "DIFFBENCH");
                let success = !res.timed_out
                    && (res.natural_success() || res.killed_after_done)
                    && parsed.done;
                self.peak
                    .update(res.peak_rss_bytes, "ui-workbench --diff-bench");
                let record = record_from_run("diff", "diff-bench", &argv, &res, &parsed, success);
                if !success {
                    let reason = format!("diff bench 未完成：{}", failure_detail(&res, &parsed));
                    self.runs.push(record);
                    self.push_diff_missing(&reason);
                    return;
                }
                self.runs.push(record);
                let base = format!(
                    "ui-workbench --diff-bench 自建临时夹具；scroll_frames={}",
                    fmt_opt_num(parsed.last("scroll_frames"))
                );
                let small_applied = parsed.last("small_select_to_applied_ms");
                let cached_applied = parsed.last("cached_select_to_applied_ms");
                let small_frame = parsed.last("small_select_to_first_frame_ms");
                let cached_frame = parsed.last("cached_select_to_first_frame_ms");
                let skeleton = parsed.last("large_skeleton_first_frame_ms");
                let large_applied = parsed.last("large_select_to_applied_ms");
                let large_load = parsed.last("large_load_ms");
                let parse_ms = parsed.last("parse_ms");
                let scroll_p99 = parsed.last("scroll_frame_p99_ms");
                let scroll_fps = parsed.last("scroll_fps_median_est");
                self.samples.push(single_sample(
                    "commit_switch_ms",
                    "切换普通 commit（diff ≤2,000 行）到 Diff 上屏",
                    "ms",
                    "commit_switch_ms",
                    src,
                    small_frame,
                    &format!(
                        "first_frame=small_select_to_first_frame_ms；applied={} ms（信息）；{base}",
                        small_applied
                            .map(|v| format!("{v:.2}"))
                            .unwrap_or_else(|| "—".to_string())
                    ),
                    "DIFFBENCH 输出缺少 small_select_to_first_frame_ms",
                ));
                self.samples.push(single_sample(
                    "commit_switch_cached_ms",
                    "切换普通 commit 命中缓存到 Diff 上屏",
                    "ms",
                    "commit_switch_cached_ms",
                    src,
                    cached_frame,
                    &format!(
                        "first_frame=cached_select_to_first_frame_ms；applied={} ms（信息）；{base}",
                        cached_applied
                            .map(|v| format!("{v:.2}"))
                            .unwrap_or_else(|| "—".to_string())
                    ),
                    "DIFFBENCH 输出缺少 cached_select_to_first_frame_ms",
                ));
                self.samples.push(single_sample(
                    "large_diff_skeleton_ms",
                    "打开 50,000 行大 Diff 首屏骨架出现",
                    "ms",
                    "large_diff_skeleton_ms",
                    src,
                    skeleton,
                    &format!(
                        "large_skeleton_first_frame_ms；large_select_to_applied={} ms（信息）；{base}",
                        large_applied
                            .map(|v| format!("{v:.2}"))
                            .unwrap_or_else(|| "—".to_string())
                    ),
                    "DIFFBENCH 输出缺少 large_skeleton_first_frame_ms",
                ));
                self.samples.push(single_sample(
                    "large_diff_scroll_p99_ms",
                    "50k Diff 滚动帧耗时 p99（不阻塞滚动）",
                    "ms",
                    "large_diff_scroll_p99_ms",
                    src,
                    scroll_p99,
                    &format!(
                        "{base}；scroll_events={}",
                        fmt_opt_num(parsed.last("scroll_events"))
                    ),
                    "DIFFBENCH 输出缺少 scroll_frame_p99_ms",
                ));
                self.samples.push(single_sample(
                    "large_diff_scroll_fps",
                    "50k Diff 滚动帧率（≥110 FPS 目标）",
                    "fps",
                    "large_diff_scroll_fps_min",
                    src,
                    scroll_fps,
                    &format!(
                        "{base}；scroll_events={}",
                        fmt_opt_num(parsed.last("scroll_events"))
                    ),
                    "DIFFBENCH 输出缺少 scroll_fps_median_est",
                ));
                info_if_present(
                    &mut self.samples,
                    "commit_switch_applied_ms",
                    "普通 commit 切换 payload 应用耗时（信息）",
                    "ms",
                    src,
                    small_applied,
                    &base,
                );
                info_if_present(
                    &mut self.samples,
                    "commit_switch_cached_applied_ms",
                    "普通 commit 缓存命中 payload 应用耗时（信息）",
                    "ms",
                    src,
                    cached_applied,
                    &base,
                );
                info_if_present(
                    &mut self.samples,
                    "large_diff_applied_ms",
                    "50k Diff 全量应用耗时（信息）",
                    "ms",
                    src,
                    large_applied,
                    &base,
                );
                info_if_present(
                    &mut self.samples,
                    "large_diff_load_ms",
                    "50k Diff 加载耗时（信息）",
                    "ms",
                    src,
                    large_load,
                    &base,
                );
                info_if_present(
                    &mut self.samples,
                    "large_diff_parse_ms",
                    "50k Diff 解析耗时（信息）",
                    "ms",
                    src,
                    parse_ms,
                    &base,
                );
            }
            Err(err) => {
                self.runs
                    .push(spawn_error_record("diff", "diff-bench", &argv, err.clone()));
                self.push_diff_missing(&format!("diff bench 启动失败：{err}"));
            }
        }
    }

    fn push_diff_skipped(&mut self, reason: &str) {
        let src = "ui-workbench --diff-bench";
        self.samples.push(Sample::skipped(
            "commit_switch_ms",
            "切换普通 commit（diff ≤2,000 行）到 Diff 上屏",
            "ms",
            "commit_switch_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "commit_switch_cached_ms",
            "切换普通 commit 命中缓存到 Diff 上屏",
            "ms",
            "commit_switch_cached_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "large_diff_skeleton_ms",
            "打开 50,000 行大 Diff 首屏骨架出现",
            "ms",
            "large_diff_skeleton_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "large_diff_scroll_p99_ms",
            "50k Diff 滚动帧耗时 p99（不阻塞滚动）",
            "ms",
            "large_diff_scroll_p99_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "large_diff_scroll_fps",
            "50k Diff 滚动帧率（≥110 FPS 目标）",
            "fps",
            "large_diff_scroll_fps_min",
            src,
            reason,
        ));
    }

    fn push_diff_missing(&mut self, reason: &str) {
        let src = "ui-workbench --diff-bench";
        self.samples.push(Sample::missing(
            "commit_switch_ms",
            "切换普通 commit（diff ≤2,000 行）到 Diff 上屏",
            "ms",
            "commit_switch_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "commit_switch_cached_ms",
            "切换普通 commit 命中缓存到 Diff 上屏",
            "ms",
            "commit_switch_cached_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "large_diff_skeleton_ms",
            "打开 50,000 行大 Diff 首屏骨架出现",
            "ms",
            "large_diff_skeleton_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "large_diff_scroll_p99_ms",
            "50k Diff 滚动帧耗时 p99（不阻塞滚动）",
            "ms",
            "large_diff_scroll_p99_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "large_diff_scroll_fps",
            "50k Diff 滚动帧率（≥110 FPS 目标）",
            "fps",
            "large_diff_scroll_fps_min",
            src,
            reason,
        ));
    }

    fn run_status(&mut self) {
        let src = "ui-workbench --status-bench";
        if !self.dirty_exists {
            self.push_status_skipped("dirty-50k 夹具缺失");
            return;
        }
        let Some(bin) = self.workbench_bin else {
            self.push_status_skipped(
                "未找到 ui-workbench 可执行文件（cargo build --release -p ui-workbench）",
            );
            return;
        };
        let argv = build_status_bench_args(self.dirty_path);
        let opts = self.run_opts("STATUSBENCH done", 500);
        match run_command(bin, &argv, &opts) {
            Ok(res) => {
                let parsed = BenchOutput::parse(&res.stdout, "STATUSBENCH");
                let entries = parsed.last("entries");
                let success = !res.timed_out
                    && (res.natural_success() || res.killed_after_done)
                    && parsed.done
                    && entries.is_some_and(|v| v > 0.0);
                self.peak
                    .update(res.peak_rss_bytes, "ui-workbench --status-bench");
                let record =
                    record_from_run("status", "status-bench", &argv, &res, &parsed, success);
                if !success {
                    let reason = if parsed.done && entries == Some(0.0) {
                        "STATUSBENCH entries=0（夹具不是脏工作区？）".to_string()
                    } else {
                        format!("status bench 未完成：{}", failure_detail(&res, &parsed))
                    };
                    self.runs.push(record);
                    self.push_status_missing(&reason);
                    return;
                }
                self.runs.push(record);
                let detail = format!(
                    "{}；entries={} staged={} unstaged={} untracked={} unmerged={} rows={} scan_ms={}",
                    self.fixture_suffix(self.dirty_path),
                    fmt_opt_num(entries),
                    fmt_opt_num(parsed.last("staged")),
                    fmt_opt_num(parsed.last("unstaged")),
                    fmt_opt_num(parsed.last("untracked")),
                    fmt_opt_num(parsed.last("unmerged")),
                    fmt_opt_num(parsed.last("rows")),
                    fmt_opt_num(parsed.last("scan_ms")),
                );
                self.samples.push(single_sample(
                    "status_load_ms",
                    "50k 脏区 status 首屏加载（工程默认目标）",
                    "ms",
                    "status_load_ms",
                    src,
                    parsed.last("load_ms"),
                    &detail,
                    "STATUSBENCH 输出缺少 load_ms",
                ));
                self.samples.push(single_sample(
                    "status_scroll_fps",
                    "50k 脏区 status 列表滚动帧率",
                    "fps",
                    "status_scroll_fps_min",
                    src,
                    parsed.last("scroll_fps_median_est"),
                    &detail,
                    "STATUSBENCH 输出缺少 scroll_fps_median_est",
                ));
                self.samples.push(single_sample(
                    "status_scroll_p99_ms",
                    "50k 脏区 status 列表滚动帧耗时 p99",
                    "ms",
                    "status_scroll_p99_ms",
                    src,
                    parsed.last("scroll_frame_p99_ms"),
                    &detail,
                    "STATUSBENCH 输出缺少 scroll_frame_p99_ms",
                ));
                info_if_present(
                    &mut self.samples,
                    "status_scan_ms",
                    "status 后台扫描耗时（信息）",
                    "ms",
                    src,
                    parsed.last("scan_ms"),
                    &detail,
                );
                info_if_present(
                    &mut self.samples,
                    "status_entries",
                    "status 条目数（信息）",
                    "count",
                    src,
                    entries,
                    &detail,
                );
            }
            Err(err) => {
                self.runs.push(spawn_error_record(
                    "status",
                    "status-bench",
                    &argv,
                    err.clone(),
                ));
                self.push_status_missing(&format!("status bench 启动失败：{err}"));
            }
        }
    }

    fn push_status_skipped(&mut self, reason: &str) {
        let src = "ui-workbench --status-bench";
        self.samples.push(Sample::skipped(
            "status_load_ms",
            "50k 脏区 status 首屏加载（工程默认目标）",
            "ms",
            "status_load_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "status_scroll_fps",
            "50k 脏区 status 列表滚动帧率",
            "fps",
            "status_scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "status_scroll_p99_ms",
            "50k 脏区 status 列表滚动帧耗时 p99",
            "ms",
            "status_scroll_p99_ms",
            src,
            reason,
        ));
    }

    fn push_status_missing(&mut self, reason: &str) {
        let src = "ui-workbench --status-bench";
        self.samples.push(Sample::missing(
            "status_load_ms",
            "50k 脏区 status 首屏加载（工程默认目标）",
            "ms",
            "status_load_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "status_scroll_fps",
            "50k 脏区 status 列表滚动帧率",
            "fps",
            "status_scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "status_scroll_p99_ms",
            "50k 脏区 status 列表滚动帧耗时 p99",
            "ms",
            "status_scroll_p99_ms",
            src,
            reason,
        ));
    }

    fn run_watcher(&mut self) {
        let src = "watcher RepoWatcher (in-process)";
        if !self.dirty_exists {
            self.push_watcher_skipped("dirty-50k 夹具缺失");
            return;
        }
        match run_watcher_stress(self.dirty_path, &self.budget.general) {
            Ok(m) => {
                let mut metrics = BTreeMap::new();
                metrics.insert("writes".to_string(), m.writes as f64);
                metrics.insert("batches".to_string(), m.batches as f64);
                metrics.insert("files".to_string(), m.files as f64);
                metrics.insert("batch_rate_per_sec".to_string(), m.batches_per_sec);
                metrics.insert("max_paths_per_batch".to_string(), m.max_paths as f64);
                metrics.insert("truncated_batches".to_string(), m.truncated_batches as f64);
                if let Some(gap) = m.min_gap_ms {
                    metrics.insert("min_gap_ms".to_string(), gap);
                }
                metrics.insert("duration_ms".to_string(), m.duration_ms);
                self.runs.push(RunRecord {
                    suite: "watcher".to_string(),
                    mode: "in-process notify debounce stress".to_string(),
                    argv: Vec::new(),
                    exit_code: Some(0),
                    success: m.batches > 0,
                    timed_out: false,
                    killed_after_done: false,
                    duration_ms: m.duration_ms,
                    peak_rss_mb: None,
                    done_marker: true,
                    error: if m.batches > 0 {
                        None
                    } else {
                        Some("压测期间未收到 ChangeBatch".to_string())
                    },
                    metrics,
                    flags: BTreeMap::new(),
                });
                let detail = format!(
                    "{}；写入 {} 次（{} 文件，{} 秒）；批次数 {}（{:.2} 批/秒）；单批最大路径 {}；截断批 {}",
                    self.fixture_suffix(self.dirty_path),
                    m.writes,
                    m.files,
                    self.budget.general.watcher_write_seconds,
                    m.batches,
                    m.batches_per_sec,
                    m.max_paths,
                    m.truncated_batches
                );
                if m.batches == 0 {
                    self.samples.push(Sample::missing(
                        "watcher_min_refresh_gap_ms",
                        "50k 脏区连续写入时 status 合并刷新最小间隔",
                        "ms",
                        "watcher_min_refresh_gap_ms",
                        src,
                        "未收到 ChangeBatch（watcher 未触发或夹具无文件）",
                    ));
                    self.samples.push(Sample::missing(
                        "watcher_batches_per_sec_max",
                        "50k 脏区连续写入时 status 合并刷新批频率",
                        "批/s",
                        "watcher_batches_per_sec_max",
                        src,
                        "未收到 ChangeBatch（watcher 未触发或夹具无文件）",
                    ));
                } else {
                    self.samples.push(single_sample(
                        "watcher_min_refresh_gap_ms",
                        "50k 脏区连续写入时 status 合并刷新最小间隔",
                        "ms",
                        "watcher_min_refresh_gap_ms",
                        src,
                        m.min_gap_ms,
                        &detail,
                        "批次数 <2，无法计算最小间隔",
                    ));
                    self.samples.push(Sample::measured(
                        "watcher_batches_per_sec_max",
                        "50k 脏区连续写入时 status 合并刷新批频率",
                        "批/s",
                        m.batches_per_sec,
                        "watcher_batches_per_sec_max",
                        src,
                        &detail,
                    ));
                }
                info_if_present(
                    &mut self.samples,
                    "watcher_max_paths_per_batch",
                    "单批路径数上限（信息）",
                    "count",
                    src,
                    Some(m.max_paths as f64),
                    &detail,
                );
                info_if_present(
                    &mut self.samples,
                    "watcher_truncated_batches",
                    "截断批次数（信息）",
                    "count",
                    src,
                    Some(m.truncated_batches as f64),
                    &detail,
                );
            }
            Err(err) => {
                self.runs.push(RunRecord {
                    suite: "watcher".to_string(),
                    mode: "in-process notify debounce stress".to_string(),
                    success: false,
                    error: Some(err.clone()),
                    ..Default::default()
                });
                self.push_watcher_missing(&format!("watcher 压测失败：{err}"));
            }
        }
    }

    fn push_watcher_skipped(&mut self, reason: &str) {
        let src = "watcher RepoWatcher (in-process)";
        self.samples.push(Sample::skipped(
            "watcher_min_refresh_gap_ms",
            "50k 脏区连续写入时 status 合并刷新最小间隔",
            "ms",
            "watcher_min_refresh_gap_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "watcher_batches_per_sec_max",
            "50k 脏区连续写入时 status 合并刷新批频率",
            "批/s",
            "watcher_batches_per_sec_max",
            src,
            reason,
        ));
    }

    fn push_watcher_missing(&mut self, reason: &str) {
        let src = "watcher RepoWatcher (in-process)";
        self.samples.push(Sample::missing(
            "watcher_min_refresh_gap_ms",
            "50k 脏区连续写入时 status 合并刷新最小间隔",
            "ms",
            "watcher_min_refresh_gap_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "watcher_batches_per_sec_max",
            "50k 脏区连续写入时 status 合并刷新批频率",
            "批/s",
            "watcher_batches_per_sec_max",
            src,
            reason,
        ));
    }

    fn run_uigraph(&mut self) {
        let src = "ui-graph --bench --verify";
        if !self.repo_exists {
            self.push_uigraph_skipped("repo-1m 夹具缺失");
            return;
        }
        let Some(bin) = self.uigraph_bin else {
            self.push_uigraph_skipped(
                "未找到 ui-graph 可执行文件（cargo build --release -p ui-graph）",
            );
            return;
        };
        let argv = build_uigraph_args(self.repo_path, self.budget.general.graph_max_count);
        let opts = self.run_opts("BENCH done", 1000);
        match run_command(bin, &argv, &opts) {
            Ok(res) => {
                let parsed = BenchOutput::parse(&res.stdout, "BENCH");
                let success = !res.timed_out
                    && (res.natural_success() || res.killed_after_done)
                    && parsed.done;
                self.peak
                    .update(res.peak_rss_bytes, "ui-graph --bench --verify");
                let record =
                    record_from_run("uigraph", "bench+verify", &argv, &res, &parsed, success);
                if !success {
                    let reason =
                        format!("ui-graph bench 未完成：{}", failure_detail(&res, &parsed));
                    self.runs.push(record);
                    self.push_uigraph_missing(&reason);
                    self.samples.push(Sample::skipped(
                        "uigraph_verify",
                        "ui-graph --verify 与 git CLI 对照（1=通过）",
                        "count",
                        "",
                        src,
                        "bench 未完成，verify 未采集",
                    ));
                    return;
                }
                self.runs.push(record);
                let base = format!(
                    "{}；loaded_rows={}",
                    self.fixture_suffix(self.repo_path),
                    fmt_opt_num(parsed.last("loaded_rows"))
                );
                self.samples.push(single_sample(
                    "uigraph_first_paint_ms",
                    "ui-graph 切片首屏 Commit Graph 可见",
                    "ms",
                    "uigraph_first_paint_ms",
                    src,
                    parsed.last("first_paint_ms"),
                    &base,
                    "BENCH 输出缺少 first_paint_ms",
                ));
                self.samples.push(single_sample(
                    "uigraph_scroll_fps",
                    "ui-graph 切片滚动帧率",
                    "fps",
                    "uigraph_scroll_fps_min",
                    src,
                    parsed.last("scroll_fps_median_est"),
                    &base,
                    "BENCH 输出缺少 scroll_fps_median_est",
                ));
                self.samples.push(single_sample(
                    "uigraph_scroll_p99_ms",
                    "ui-graph 切片滚动帧耗时 p99",
                    "ms",
                    "uigraph_scroll_p99_ms",
                    src,
                    parsed.last("scroll_frame_p99_ms"),
                    &base,
                    "BENCH 输出缺少 scroll_frame_p99_ms",
                ));
                info_if_present(
                    &mut self.samples,
                    "uigraph_load_ms",
                    "ui-graph 后台加载完成（信息）",
                    "ms",
                    src,
                    parsed.last("load_ms"),
                    &base,
                );
                info_if_present(
                    &mut self.samples,
                    "uigraph_first_batch_ms",
                    "ui-graph 首批数据到达（信息）",
                    "ms",
                    src,
                    parsed.last("first_batch_ms"),
                    &base,
                );
                match parse_verify(&res.stdout) {
                    Some(verify) => {
                        let detail = format!(
                            "VERIFY 摘要：{}；检查项 {}",
                            truncate_chars(&verify.raw, 240),
                            verify
                                .checks
                                .iter()
                                .map(|(k, v)| format!("{k}={v}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        );
                        self.samples.push(
                            Sample::measured(
                                "uigraph_verify",
                                "ui-graph --verify 与 git CLI 对照（1=通过）",
                                "count",
                                if verify.all_ok { 1.0 } else { 0.0 },
                                "",
                                src,
                                &detail,
                            )
                            .with_inline_limit(LimitSpec {
                                value: 1.0,
                                direction: Direction::Min,
                            }),
                        );
                    }
                    None => {
                        self.samples.push(Sample::skipped(
                            "uigraph_verify",
                            "ui-graph --verify 与 git CLI 对照（1=通过）",
                            "count",
                            "",
                            src,
                            "VERIFY 行未在采集窗口内输出（未验证）",
                        ));
                    }
                }
            }
            Err(err) => {
                self.runs.push(spawn_error_record(
                    "uigraph",
                    "bench+verify",
                    &argv,
                    err.clone(),
                ));
                self.push_uigraph_missing(&format!("ui-graph 启动失败：{err}"));
                self.samples.push(Sample::skipped(
                    "uigraph_verify",
                    "ui-graph --verify 与 git CLI 对照（1=通过）",
                    "count",
                    "",
                    src,
                    "bench 启动失败，verify 未采集",
                ));
            }
        }
    }

    fn push_uigraph_skipped(&mut self, reason: &str) {
        let src = "ui-graph --bench --verify";
        self.samples.push(Sample::skipped(
            "uigraph_first_paint_ms",
            "ui-graph 切片首屏 Commit Graph 可见",
            "ms",
            "uigraph_first_paint_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "uigraph_scroll_fps",
            "ui-graph 切片滚动帧率",
            "fps",
            "uigraph_scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "uigraph_scroll_p99_ms",
            "ui-graph 切片滚动帧耗时 p99",
            "ms",
            "uigraph_scroll_p99_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "uigraph_verify",
            "ui-graph --verify 与 git CLI 对照（1=通过）",
            "count",
            "",
            src,
            reason,
        ));
    }

    fn push_uigraph_missing(&mut self, reason: &str) {
        let src = "ui-graph --bench --verify";
        self.samples.push(Sample::missing(
            "uigraph_first_paint_ms",
            "ui-graph 切片首屏 Commit Graph 可见",
            "ms",
            "uigraph_first_paint_ms",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "uigraph_scroll_fps",
            "ui-graph 切片滚动帧率",
            "fps",
            "uigraph_scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "uigraph_scroll_p99_ms",
            "ui-graph 切片滚动帧耗时 p99",
            "ms",
            "uigraph_scroll_p99_ms",
            src,
            reason,
        ));
    }

    fn push_rss_row(&mut self) {
        let label = "UI bench 运行期峰值 RSS（常规工作集 ≤300–500 MB）";
        let src = "external RSS sampler";
        let api = if cfg!(target_os = "windows") {
            "K32GetProcessMemoryInfo"
        } else if cfg!(target_os = "linux") {
            "/proc/<pid>/status VmRSS"
        } else if cfg!(target_os = "macos") {
            "proc_pidinfo(PROC_PIDTASKINFO)"
        } else {
            "unsupported"
        };
        if let Some(bytes) = self.peak.bytes {
            self.samples.push(Sample::measured(
                "rss_peak_mb",
                label,
                "MB",
                bytes_to_mb(bytes),
                "rss_max_mb",
                src,
                &format!("峰值来自 {}；系统接口 {}", self.peak.source, api),
            ));
            return;
        }
        let ui_runs_attempted = self.runs.iter().any(|r| {
            matches!(r.suite.as_str(), "graph" | "diff" | "status" | "uigraph")
                && r.mode != "in-process"
        });
        if !rss::supported() {
            self.samples.push(Sample::skipped(
                "rss_peak_mb",
                label,
                "MB",
                "rss_max_mb",
                src,
                "当前平台不支持外部 RSS 采样",
            ));
        } else if ui_runs_attempted {
            self.samples.push(Sample::missing(
                "rss_peak_mb",
                label,
                "MB",
                "rss_max_mb",
                src,
                "UI bench 已尝试启动但未采到 RSS（进程过早退出或启动失败）",
            ));
        } else {
            self.samples.push(Sample::skipped(
                "rss_peak_mb",
                label,
                "MB",
                "rss_max_mb",
                src,
                "未运行 UI bench（二进制或夹具缺失，或未选择对应 suite）",
            ));
        }
    }

    fn run_soak(&mut self) {
        let src = "ui-workbench <repo> 静置";
        let seconds = self.budget.general.soak_seconds;
        if seconds == 0 {
            self.push_soak_skipped(
                src,
                "未启用（--soak-seconds 600 可执行 §6.4 完整 10 分钟静置采样）",
            );
            return;
        }
        if !self.repo_exists {
            self.push_soak_skipped(src, "repo-1m 夹具缺失");
            return;
        }
        let Some(bin) = self.workbench_bin else {
            self.push_soak_skipped(
                src,
                "未找到 ui-workbench 可执行文件（cargo build --release -p ui-workbench）",
            );
            return;
        };
        let state_dir =
            std::env::temp_dir().join(format!("bosk-perf-gate-soak-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state_dir);
        let argv = build_soak_args(self.repo_path, &state_dir);
        let result = run_soak_process(
            bin,
            &argv,
            Duration::from_secs(seconds),
            Duration::from_millis(self.budget.general.soak_sample_interval_ms),
        );
        let _ = fs::remove_dir_all(&state_dir);
        match result {
            Ok(soak) => {
                let mut metrics = BTreeMap::new();
                metrics.insert("samples".to_string(), soak.samples.len() as f64);
                metrics.insert("duration_ms".to_string(), soak.duration_ms);
                let early = soak.early_exit_code;
                self.peak.update(soak.peak_rss_bytes, "ui-workbench soak");
                self.runs.push(RunRecord {
                    suite: "soak".to_string(),
                    mode: "idle RSS soak".to_string(),
                    argv,
                    exit_code: early,
                    success: early.is_none() && soak.samples.len() >= 2,
                    timed_out: false,
                    killed_after_done: early.is_none(),
                    duration_ms: soak.duration_ms,
                    peak_rss_mb: soak.peak_rss_bytes.map(bytes_to_mb),
                    done_marker: false,
                    error: early.map(|code| format!("进程提前退出 exit={code}")),
                    metrics,
                    flags: BTreeMap::new(),
                });
                if let Some(code) = early {
                    let reason =
                        format!("ui-workbench 静置期间提前退出（exit={code}），采样不完整");
                    self.push_soak_missing(src, &reason);
                    return;
                }
                match soak.max_rss_bytes {
                    Some(max_bytes) => {
                        self.samples.push(Sample::measured(
                            "soak_rss_max_mb",
                            "长驻内存静置峰值 RSS",
                            "MB",
                            bytes_to_mb(max_bytes),
                            "soak_rss_max_mb",
                            src,
                            &format!(
                                "{}；静置 {} s，采样 {} 次（每 {} ms），系统接口 {}",
                                self.fixture_suffix(self.repo_path),
                                seconds,
                                soak.samples.len(),
                                self.budget.general.soak_sample_interval_ms,
                                "外部 RSS sampler"
                            ),
                        ));
                    }
                    None => self
                        .push_soak_missing(src, "静置期间未采到 RSS（进程过早退出或系统接口失败）"),
                }
                match soak.growth_mb {
                    Some(growth) => {
                        self.samples.push(Sample::measured(
                            "soak_rss_growth_mb",
                            "长驻内存静置 RSS 增长（5s 基线后）",
                            "MB",
                            growth,
                            "soak_rss_growth_mb",
                            src,
                            &format!(
                                "采样 {} 次；增长 = 末次 - 基线（{}）",
                                soak.samples.len(),
                                if soak.duration_ms > 10_000.0 {
                                    ">=5s 首次采样"
                                } else {
                                    "中点后首次采样"
                                }
                            ),
                        ));
                    }
                    None => self.push_soak_missing(src, "静置采样点不足（<2），无法计算 RSS 增长"),
                }
            }
            Err(err) => {
                self.runs.push(RunRecord {
                    suite: "soak".to_string(),
                    mode: "idle RSS soak".to_string(),
                    argv,
                    success: false,
                    error: Some(err.clone()),
                    ..Default::default()
                });
                self.push_soak_missing(src, &format!("静置采样失败：{err}"));
            }
        }
    }

    fn push_soak_skipped(&mut self, src: &str, reason: &str) {
        self.samples.push(Sample::skipped(
            "soak_rss_max_mb",
            "长驻内存静置峰值 RSS",
            "MB",
            "soak_rss_max_mb",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "soak_rss_growth_mb",
            "长驻内存静置 RSS 增长（5s 基线后）",
            "MB",
            "soak_rss_growth_mb",
            src,
            reason,
        ));
    }

    fn push_soak_missing(&mut self, src: &str, reason: &str) {
        self.samples.push(Sample::missing(
            "soak_rss_max_mb",
            "长驻内存静置峰值 RSS",
            "MB",
            "soak_rss_max_mb",
            src,
            reason,
        ));
        self.samples.push(Sample::missing(
            "soak_rss_growth_mb",
            "长驻内存静置 RSS 增长（5s 基线后）",
            "MB",
            "soak_rss_growth_mb",
            src,
            reason,
        ));
    }
}

#[derive(Debug, Clone)]
pub struct WatcherMeasurement {
    pub writes: u64,
    pub batches: usize,
    pub files: usize,
    pub min_gap_ms: Option<f64>,
    pub max_gap_ms: Option<f64>,
    pub batches_per_sec: f64,
    pub max_paths: usize,
    pub truncated_batches: usize,
    pub duration_ms: f64,
}

/// 纯函数：由每批 flushed_at 时间戳（ms）计算相邻最小/最大间隔。
pub fn compute_gaps_ms(flushed_ms: &[f64]) -> (Option<f64>, Option<f64>) {
    let gaps: Vec<f64> = flushed_ms
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).max(0.0))
        .collect();
    (
        gaps.iter().copied().reduce(f64::min),
        gaps.iter().copied().reduce(f64::max),
    )
}

fn collect_regular_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(root).map_err(|e| format!("读取目录 {} 失败: {e}", root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("遍历 {} 失败: {e}", root.display()))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name == ".git" || name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_regular_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn run_watcher_stress(
    root: &Path,
    general: &crate::config::General,
) -> Result<WatcherMeasurement, String> {
    let mut files = Vec::new();
    collect_regular_files(root, &mut files)?;
    files.sort();
    let file_count = files.len();
    if file_count == 0 {
        return Err(format!("夹具 {} 中没有可写普通文件", root.display()));
    }
    let (watcher, rx) =
        RepoWatcher::new(root).map_err(|e| format!("启动 RepoWatcher 失败: {e}"))?;
    let start = Instant::now();
    let write_seconds = general.watcher_write_seconds;
    let write_deadline = start + Duration::from_secs(write_seconds);
    let per_round = general.watcher_writes_per_round as usize;
    let pause = Duration::from_millis(general.watcher_round_pause_ms);
    let writer = thread::spawn(move || -> Result<u64, String> {
        let mut writes: u64 = 0;
        let mut round: u64 = 0;
        while Instant::now() < write_deadline {
            for j in 0..per_round {
                let idx = (round as usize * per_round + j) % files.len();
                let path = &files[idx];
                fs::write(path, format!("perf-gate dirty {round}-{j}\n"))
                    .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
                writes += 1;
            }
            round += 1;
            if !pause.is_zero() {
                thread::sleep(pause);
            }
        }
        Ok(writes)
    });

    let mut flushed_ms: Vec<f64> = Vec::new();
    let mut max_paths = 0usize;
    let mut truncated_batches = 0usize;
    let recv_deadline = write_deadline + Duration::from_millis(1600);
    loop {
        let now = Instant::now();
        if now >= recv_deadline {
            break;
        }
        match rx.recv_timeout(recv_deadline - now) {
            Ok(batch) => {
                let flushed = batch.flushed_at().unwrap_or_else(Instant::now);
                flushed_ms.push(flushed.duration_since(start).as_secs_f64() * 1000.0);
                let paths = batch.worktree_paths().len();
                max_paths = max_paths.max(paths);
                if batch.is_truncated() {
                    truncated_batches += 1;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                watcher.stop();
                let _ = writer.join();
                return Err("watcher 通道在压测中断开".to_string());
            }
        }
    }
    let write_result = writer
        .join()
        .map_err(|_| "watcher 写入线程 panic".to_string())?;
    watcher.stop();
    let writes = write_result?;
    let (min_gap_ms, max_gap_ms) = compute_gaps_ms(&flushed_ms);
    let batches = flushed_ms.len();
    Ok(WatcherMeasurement {
        writes,
        batches,
        files: file_count,
        min_gap_ms,
        max_gap_ms,
        batches_per_sec: batches as f64 / write_seconds as f64,
        max_paths,
        truncated_batches,
        duration_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

#[derive(Debug, Default)]
struct SoakResult {
    samples: Vec<(f64, u64)>,
    duration_ms: f64,
    peak_rss_bytes: Option<u64>,
    max_rss_bytes: Option<u64>,
    growth_mb: Option<f64>,
    early_exit_code: Option<i32>,
}

fn run_soak_process(
    program: &Path,
    args: &[String],
    duration: Duration,
    interval: Duration,
) -> Result<SoakResult, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", program.display()))?;
    let pid = child.id();
    let start = Instant::now();
    let deadline = start + duration;
    let mut samples: Vec<(f64, u64)> = Vec::new();
    let mut early_exit_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                early_exit_code = Some(status.code().unwrap_or(-1));
                break;
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等待 {} 失败: {err}", program.display()));
            }
        }
        let now = Instant::now();
        if let Some(bytes) = rss::sample_rss_bytes(pid) {
            samples.push((now.duration_since(start).as_secs_f64() * 1000.0, bytes));
        }
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let sleep_for = interval.min(remaining).max(Duration::from_millis(10));
        thread::sleep(sleep_for);
    }
    if early_exit_code.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let peak_rss_bytes = samples.iter().map(|(_, bytes)| *bytes).max();
    let max_rss_bytes = peak_rss_bytes;
    let growth_mb = if samples.len() >= 2 {
        let baseline_idx = if duration_ms > 10_000.0 {
            samples
                .iter()
                .position(|(ms, _)| *ms >= 5000.0)
                .unwrap_or(0)
        } else {
            samples
                .iter()
                .position(|(ms, _)| *ms >= duration_ms / 2.0)
                .unwrap_or(0)
        };
        let first = samples[baseline_idx].1 as f64;
        let last = samples[samples.len() - 1].1 as f64;
        Some((last - first) / (1024.0 * 1024.0))
    } else {
        None
    };
    Ok(SoakResult {
        samples,
        duration_ms,
        peak_rss_bytes,
        max_rss_bytes,
        growth_mb,
        early_exit_code,
    })
}

fn env_truthy(key: &str) -> bool {
    std::env::var(key)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// 门禁主流程：解析配置/夹具/二进制，执行各 suite，写报告文件。
pub fn run(opts: Options) -> Result<RunOutcome, String> {
    let platform = Platform::current();
    let mut budget = Budget::embedded()?;
    let config_path = opts
        .config_path
        .clone()
        .or_else(|| nonempty_env("BOSK_PERF_CONFIG").map(PathBuf::from));
    let mut fixture_notes = Vec::new();
    if let Some(path) = config_path {
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("读取配置 {} 失败: {e}", path.display()))?;
        budget
            .overlay_toml(&text)
            .map_err(|e| format!("解析配置 {} 失败: {e}", path.display()))?;
    }
    budget.apply_env_overrides(|key| std::env::var(key).ok())?;
    for (key, raw) in &opts.sets {
        budget
            .set_any(key, raw)
            .map_err(|e| format!("--set {key}={raw}: {e}"))?;
    }
    for (key, raw) in &opts.limits {
        budget
            .set_limit(key, raw)
            .map_err(|e| format!("--limit {key}={raw}: {e}"))?;
    }
    if let Some(runs) = opts.cold_runs {
        if runs == 0 {
            return Err("--cold-runs 必须 >= 1".to_string());
        }
        budget.general.cold_runs = runs;
    }
    if let Some(seconds) = opts.soak_seconds {
        budget.general.soak_seconds = seconds;
    }
    let env_relax = match nonempty_env("BOSK_PERF_RELAX") {
        Some(raw) => Some(
            raw.trim()
                .parse::<f64>()
                .map_err(|_| format!("BOSK_PERF_RELAX 无法解析为数值: {raw:?}"))?,
        ),
        None => None,
    };
    let relax = opts.relax.or(env_relax).unwrap_or(if opts.ci {
        budget.general.ci_relax_multiplier
    } else {
        1.0
    });
    if !relax.is_finite() || relax <= 0.0 {
        return Err(format!("阈值放宽倍数必须为有限正数，收到 {relax}"));
    }
    let warn_only = opts.warn_only || opts.ci || env_truthy("BOSK_PERF_WARN_ONLY");
    let policy = Policy { warn_only, relax };

    let raw_suites = opts
        .suites
        .clone()
        .or_else(|| nonempty_env("BOSK_PERF_SUITES"));
    let suites = resolve_suites(raw_suites.as_deref())?;
    let enabled = |name: &str| suites.iter().any(|s| s == name);

    let fixtures_dir = opts
        .fixtures_dir
        .clone()
        .unwrap_or_else(default_fixtures_dir);
    let mut small_repo_commits = None;
    let mut small_dirty_files = None;
    let small_mode = opts.generate_small;
    let (repo_path, dirty_path) = if opts.generate_small {
        let info = ensure_small_fixtures(
            &fixtures_dir,
            budget.general.small_commits,
            budget.general.small_files,
            opts.regenerate_small,
        )?;
        small_repo_commits = Some(info.repo_commits);
        small_dirty_files = Some(info.dirty_files);
        fixture_notes.push(format!(
            "小型合成夹具模式：repo-small={} commits（git fast-import 真实提交）；dirty-small={} 文件（tracked={} modified={} untracked={}）；仅用于 CI/快速冒烟，不等价于 §6.4 的 1M 提交 / 50k 文件全量预算验证",
            info.repo_commits,
            info.dirty_files,
            info.dirty_tracked,
            info.dirty_modified,
            info.dirty_untracked
        ));
        (
            opts.repo_1m.clone().unwrap_or(info.repo_path),
            opts.dirty_50k.clone().unwrap_or(info.dirty_path),
        )
    } else {
        (
            opts.repo_1m
                .clone()
                .unwrap_or_else(|| fixtures_dir.join("repo-1m")),
            opts.dirty_50k
                .clone()
                .unwrap_or_else(|| fixtures_dir.join("dirty-50k")),
        )
    };
    let repo_exists = looks_like_git_repo(&repo_path);
    let dirty_exists = looks_like_git_repo(&dirty_path);
    if !repo_exists {
        fixture_notes.push(format!("repo-1m 缺失：{}", repo_path.display()));
    }
    if !dirty_exists {
        fixture_notes.push(format!("dirty-50k 缺失：{}", dirty_path.display()));
    }
    if !repo_exists || !dirty_exists {
        fixture_notes.push(fixture_generation_hint(&fixtures_dir));
    }

    let workbench_bin = resolve_binary(
        opts.workbench_bin.as_deref(),
        "BOSK_UI_WORKBENCH_BIN",
        "ui-workbench",
    )?;
    let uigraph_bin = resolve_binary(opts.uigraph_bin.as_deref(), "BOSK_UI_GRAPH_BIN", "ui-graph")?;

    let mut notes = Vec::new();
    notes.extend(fixture_notes.iter().cloned());
    notes.push(
        "冷启动/首屏等 GUI 指标取自各 bench 内置埋点（如 first_paint_ms = RepoSession 创建→首帧提交行上屏）；本门禁不改动 ui-workbench，进程加载器/窗口系统前置时间不在内置埋点内。"
            .to_string(),
    );
    notes.push(
        "bench 子进程在输出 done 标记后由 runner 宽限 0.5–1.0 s 结束（ui-graph 不自动关窗；ui-workbench diff/status 报告后 hold 仅用于外部截图/采样）。"
            .to_string(),
    );
    notes.push(
        "长驻内存 §6.4 完整 10 分钟静置需 --soak-seconds 600；默认跳过，仅以 UI bench 运行期峰值 RSS 作常规工作集门禁。"
            .to_string(),
    );
    notes.push(
        "§6.4 的滚动 ≥110 FPS / p99 <16 ms 对应 120Hz 屏；60Hz vsync 屏帧间隔天然约 16.67 ms（约 60 FPS），默认阈值不放松，可用 --set/--limit 显式覆盖后复测。"
            .to_string(),
    );
    notes.push(
        "watcher 压测直接改写 dirty 夹具的工作区文件（与 crates/watcher/tests/stress.rs 同口径，不改变 tracker 结构）。"
            .to_string(),
    );
    if workbench_bin.is_none() {
        notes.push(
            "未找到 ui-workbench 可执行文件：请先 cargo build --release -p ui-workbench（或用 --workbench-bin / BOSK_UI_WORKBENCH_BIN 指定）。"
                .to_string(),
        );
    }
    if uigraph_bin.is_none() {
        notes.push(
            "未找到 ui-graph 可执行文件：请先 cargo build --release -p ui-graph（或用 --uigraph-bin / BOSK_UI_GRAPH_BIN 指定）。"
                .to_string(),
        );
    }

    let fixtures = FixtureSummary {
        dir: fixtures_dir.display().to_string(),
        repo_path: repo_path.display().to_string(),
        repo_exists,
        dirty_path: dirty_path.display().to_string(),
        dirty_exists,
        small_mode,
        small_repo_commits,
        small_dirty_files,
        notes: fixture_notes,
    };

    let mut gate = Gate {
        budget: &budget,
        platform,
        repo_path: &repo_path,
        dirty_path: &dirty_path,
        repo_exists,
        dirty_exists,
        workbench_bin: workbench_bin.as_deref(),
        uigraph_bin: uigraph_bin.as_deref(),
        small_mode,
        samples: Vec::new(),
        runs: Vec::new(),
        peak: PeakTracker::default(),
    };

    for suite in SUITE_NAMES {
        if *suite == "soak" {
            continue;
        }
        if !enabled(suite) {
            let reason = "未选择该 suite（--suites）";
            match *suite {
                "graph" => gate.push_graph_skipped(reason),
                "diff" => gate.push_diff_skipped(reason),
                "status" => gate.push_status_skipped(reason),
                "watcher" => gate.push_watcher_skipped(reason),
                "uigraph" => gate.push_uigraph_skipped(reason),
                _ => {}
            }
            continue;
        }
        match *suite {
            "graph" => gate.run_graph(),
            "diff" => gate.run_diff(),
            "status" => gate.run_status(),
            "watcher" => gate.run_watcher(),
            "uigraph" => gate.run_uigraph(),
            _ => {}
        }
    }
    gate.push_rss_row();
    if enabled("soak") {
        gate.run_soak();
    } else {
        gate.push_soak_skipped("ui-workbench <repo> 静置", "未选择该 suite（--suites）");
    }

    let samples = std::mem::take(&mut gate.samples);
    let runs = std::mem::take(&mut gate.runs);
    let rows = evaluate(samples, &budget, &policy);
    let report = Report {
        generated_at_utc: now_utc_string(),
        platform,
        arch: std::env::consts::ARCH.to_string(),
        fixtures,
        policy,
        rows,
        runs,
        notes,
    };
    let json = report_to_json(&report);
    let markdown = report_to_markdown(&report);
    let report_dir = opts
        .report_dir
        .unwrap_or_else(|| PathBuf::from("target/perf-gate"));
    fs::create_dir_all(&report_dir)
        .map_err(|e| format!("创建报告目录 {} 失败: {e}", report_dir.display()))?;
    let json_path = report_dir.join("perf-report.json");
    let markdown_path = report_dir.join("perf-report.md");
    fs::write(&json_path, &json).map_err(|e| format!("写入 {} 失败: {e}", json_path.display()))?;
    fs::write(&markdown_path, &markdown)
        .map_err(|e| format!("写入 {} 失败: {e}", markdown_path.display()))?;
    Ok(RunOutcome {
        report,
        markdown,
        json,
        markdown_path,
        json_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_suites_defaults_and_all_and_none() {
        let default = resolve_suites(None).unwrap();
        assert_eq!(
            default,
            SUITE_NAMES
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(resolve_suites(Some("none")).unwrap(), Vec::<String>::new());
        let all = resolve_suites(Some("all")).unwrap();
        assert_eq!(all.len(), SUITE_NAMES.len());
        let subset = resolve_suites(Some("graph, diff ,watcher")).unwrap();
        assert_eq!(subset, vec!["graph", "diff", "watcher"]);
        let dup = resolve_suites(Some("graph,graph")).unwrap();
        assert_eq!(dup, vec!["graph"]);
        assert!(resolve_suites(Some("bogus")).is_err());
        assert!(resolve_suites(Some("graph,bogus")).is_err());
    }

    #[test]
    fn argv_builders_use_argument_arrays_not_shell_strings() {
        let repo = Path::new(r"C:\Users\me\bench-fixtures\repo-1m");
        assert_eq!(
            build_workbench_graph_args(repo, 100_000),
            vec![
                "--bench",
                "--repo",
                r"C:\Users\me\bench-fixtures\repo-1m",
                "--count",
                "100000"
            ]
        );
        assert_eq!(build_diff_bench_args(), vec!["--diff-bench"]);
        assert_eq!(
            build_status_bench_args(repo),
            vec![
                "--status-bench",
                "--repo",
                r"C:\Users\me\bench-fixtures\repo-1m"
            ]
        );
        assert_eq!(
            build_uigraph_args(repo, 1000),
            vec![
                r"C:\Users\me\bench-fixtures\repo-1m",
                "--count",
                "1000",
                "--bench",
                "--verify"
            ]
        );
        let state = Path::new("/tmp/soak-state");
        assert_eq!(
            build_soak_args(Path::new("/tmp/repo"), state),
            vec!["--state-dir", "/tmp/soak-state", "/tmp/repo"]
        );
    }

    #[test]
    fn watcher_gap_computation() {
        assert_eq!(compute_gaps_ms(&[]), (None, None));
        assert_eq!(compute_gaps_ms(&[100.0]), (None, None));
        let (min, max) = compute_gaps_ms(&[100.0, 900.0, 1705.0, 2490.0]);
        assert_eq!(min, Some(785.0));
        assert_eq!(max, Some(805.0));
        let (min, max) = compute_gaps_ms(&[500.0, 400.0]);
        // 时间倒退防御：间隔按 0 计。
        assert_eq!(min, Some(0.0));
        assert_eq!(max, Some(0.0));
    }

    #[test]
    fn run_command_captures_output_and_exit_code() {
        let opts = RunOpts {
            timeout: Duration::from_secs(10),
            rss_interval: Duration::from_millis(50),
            stop_marker: None,
            done_grace: Duration::from_millis(50),
        };
        let res = run_command(Path::new("git"), &["--version".to_string()], &opts).expect("git");
        assert!(res.natural_success());
        assert!(res.stdout.to_lowercase().contains("git version"));
        // 极快进程可能在首次采样前即退出；有样本时必须为正数（采样能力由 rss 测试与真实 bench 覆盖）。
        if let Some(bytes) = res.peak_rss_bytes {
            assert!(bytes > 0);
        }
        assert!(!res.timed_out);

        let bad = run_command(
            Path::new("git"),
            &[
                "rev-parse".to_string(),
                "--verify".to_string(),
                "no-such-ref-xyz".to_string(),
            ],
            &opts,
        )
        .expect("git rev-parse");
        assert!(!bad.natural_success());
        assert!(bad.exit_code.is_some());
    }

    #[test]
    fn run_command_stops_after_done_marker() {
        // 用 git 无法输出 BENCH done；这里用 cmd/sh 打印标记后睡眠，验证 stop_marker kill 路径。
        let opts = RunOpts {
            timeout: Duration::from_secs(5),
            rss_interval: Duration::from_millis(50),
            stop_marker: Some("BENCH done".to_string()),
            done_grace: Duration::from_millis(100),
        };
        let start = Instant::now();
        let res = if cfg!(target_os = "windows") {
            let script = "Write-Output 'BENCH done'; Start-Sleep -Seconds 5";
            run_command(
                Path::new("powershell"),
                &[
                    "-NoProfile".to_string(),
                    "-Command".to_string(),
                    script.to_string(),
                ],
                &opts,
            )
        } else {
            // exec 让 sleep 替换 sh，避免 kill 后 sleep 子进程继续持有 stdout 管道。
            let script = "echo 'BENCH done'; exec sleep 5";
            run_command(
                Path::new("sh"),
                &["-c".to_string(), script.to_string()],
                &opts,
            )
        }
        .expect("spawn marker script");
        assert!(res.killed_after_done, "should stop after marker");
        assert!(!res.timed_out);
        assert!(res.stdout.contains("BENCH done"));
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}
