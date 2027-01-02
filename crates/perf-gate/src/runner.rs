//! 实测执行器：调用各 bench 模式（子进程 argv 数组）、解析输出、外部 RSS 采样、
//! 50k 脏区 watcher 合并刷新压测、可选静置 RSS 采样，并输出报告文件。

use std::collections::BTreeMap;
use std::fmt::Write as _;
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
use crate::display::{self, VsyncAdjustment};
use crate::fixture::{
    default_fixtures_dir, ensure_small_fixtures, fixture_generation_hint, looks_like_git_repo,
};
use crate::proctree;
use crate::report::{
    FixtureSummary, Policy, Report, RunRecord, Sample, evaluate, now_utc_string, report_to_json,
    report_to_markdown,
};
use crate::rss::{self, WorkingSetBreakdown};
use crate::stats::{mean, median};

pub const SUITE_NAMES: &[&str] = &["graph", "diff", "status", "watcher", "uigraph", "soak"];
/// 树杀之后等待管道读取线程看到 EOF 的有界宽限（防孙进程持有管道导致永久 join 卡死）。
const READER_JOIN_GRACE: Duration = Duration::from_secs(2);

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
    pub refresh_hz: Option<u64>,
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
    pub peak_private_bytes: Option<u64>,
    pub end_breakdown: Option<WorkingSetBreakdown>,
    /// 若在 `READER_JOIN_GRACE` 内读取线程仍未收到 EOF 而被 detach（避免卡死），置 true。
    pub readers_detached: bool,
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
    proctree::prepare_command(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", program.display()))?;
    let tree = proctree::ChildTree::bind(&child);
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
    let mut peak_private: Option<u64> = None;
    let mut kernel_peak_private: Option<u64> = None;
    let mut end_breakdown: Option<WorkingSetBreakdown> = None;
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut killed_after_done = false;
    let mut last_sample: Option<Instant> = None;
    let mut marker_seen_at: Option<Instant> = None;
    let mut child_exited = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                child_exited = true;
                break;
            }
            Ok(None) => {}
            Err(err) => {
                tree.kill_tree_and_wait(&mut child, false);
                let _ = join_readers_bounded(readers, READER_JOIN_GRACE);
                return Err(format!("等待 {} 失败: {err}", program.display()));
            }
        }
        let now = Instant::now();
        if last_sample.is_none_or(|t| now.duration_since(t) >= opts.rss_interval) {
            if let Some(sample) = rss::sample_memory(pid) {
                peak_rss =
                    Some(peak_rss.map_or(sample.rss_bytes, |prev| prev.max(sample.rss_bytes)));
                if let Some(p) = sample.private_bytes {
                    peak_private = Some(peak_private.map_or(p, |prev: u64| prev.max(p)));
                }
                if sample.kernel_peak_private_bytes.is_some() {
                    kernel_peak_private = sample.kernel_peak_private_bytes;
                }
            }
            last_sample = Some(now);
        }
        if let Some(marker) = opts.stop_marker.as_deref() {
            if marker_seen_at.is_none() && stdout_contains_line(&stdout_buf, marker) {
                // bench 已完成（不影响帧耗时埋点）：在收尾宽限内抓一次工作集构成快照，
                // 区分私有常驻页与 mmap 的 pack/idx 页缓存。
                end_breakdown = rss::sample_working_set_breakdown(pid);
                marker_seen_at = Some(now);
            }
            if let Some(seen_at) = marker_seen_at
                && now.duration_since(seen_at) >= opts.done_grace
            {
                killed_after_done = true;
                break;
            }
        }
        if now >= deadline {
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // 即使直接子进程已自行退出，也清理仍持有管道的孙进程（Job/进程组/后代快照）后再 join。
    tree.kill_tree_and_wait(&mut child, child_exited);
    let readers_detached = join_readers_bounded(readers, READER_JOIN_GRACE);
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
        peak_private_bytes: match (peak_private, kernel_peak_private) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        },
        end_breakdown,
        readers_detached,
    })
}

/// 有界等待读取线程结束：正常在树杀后毫秒级 EOF 退出；极端情况下（不可控非后代句柄持有者）
/// 超时后 drop JoinHandle（detach），线程仅持有 `Arc<Mutex<Vec<u8>>>` 缓冲，不会悬垂引用或卡死主流程。
fn join_readers_bounded(readers: Vec<thread::JoinHandle<()>>, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    while readers.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let mut detached = false;
    for handle in readers {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            detached = true;
            drop(handle);
        }
    }
    detached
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
    let (_, end_priv_res, end_mapped_res, end_img_res) = res
        .end_breakdown
        .map(|b| b.to_mb_parts())
        .unwrap_or((0.0, None, None, None));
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
        peak_private_mb: res.peak_private_bytes.map(bytes_to_mb),
        end_private_resident_mb: end_priv_res,
        end_file_mapped_resident_mb: end_mapped_res,
        end_image_resident_mb: end_img_res,
        done_marker: parsed.done,
        error: if success {
            None
        } else {
            Some(failure_detail(res, parsed))
        },
        metrics: parsed.flat_numbers(),
        flags: {
            let mut flags = parsed.flat_texts();
            if res.readers_detached {
                flags.insert("readers_detached".to_string(), "true".to_string());
            }
            flags
        },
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
    peak_private: PeakTracker,
    suite_peaks: BTreeMap<&'static str, f64>,
    breakdowns: Vec<(String, WorkingSetBreakdown)>,
    warnings: Vec<String>,
    report_dir: &'a Path,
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

    fn track_run_memory(&mut self, suite: &'static str, source: &str, res: &RunResult) {
        self.peak.update(res.peak_rss_bytes, source);
        self.peak_private.update(res.peak_private_bytes, source);
        if let Some(bytes) = res.peak_rss_bytes {
            let entry = self.suite_peaks.entry(suite).or_insert(0.0);
            let mb = bytes_to_mb(bytes);
            if mb > *entry {
                *entry = mb;
            }
        }
        if let Some(bd) = res.end_breakdown {
            self.breakdowns.push((source.to_string(), bd));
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
                    self.track_run_memory(
                        "graph",
                        &format!("ui-workbench --bench run {}", attempt + 1),
                        &res,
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
            "历史列表滚动帧率（中位数）",
            "fps",
            "scroll_fps_min",
            src,
            &fps,
            &format!("{run_detail}；{anchor_note}"),
            &missing_reason,
        ));
        self.samples.push(median_sample(
            "graph_scroll_p99_ms",
            "滚动帧耗时 p99（中位数）",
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
            "历史列表滚动帧率（中位数）",
            "fps",
            "scroll_fps_min",
            src,
            reason,
        ));
        self.samples.push(Sample::skipped(
            "graph_scroll_p99_ms",
            "滚动帧耗时 p99（中位数）",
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
                self.track_run_memory("diff", "ui-workbench --diff-bench", &res);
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
                    "50k Diff 滚动帧率",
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
            "50k Diff 滚动帧率",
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
            "50k Diff 滚动帧率",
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
                self.track_run_memory("status", "ui-workbench --status-bench", &res);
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
                    done_marker: true,
                    error: if m.batches > 0 {
                        None
                    } else {
                        Some("压测期间未收到 ChangeBatch".to_string())
                    },
                    metrics,
                    ..Default::default()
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
                self.track_run_memory("uigraph", "ui-graph --bench --verify", &res);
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
        let label = "UI bench 运行期峰值 RSS（总 WorkingSet，含 mmap pack/idx 页缓存）";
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
        let ui_runs_attempted = self.runs.iter().any(|r| {
            matches!(r.suite.as_str(), "graph" | "diff" | "status" | "uigraph")
                && r.mode != "in-process"
        });
        let suite_summary = {
            let names = [
                ("graph", "workbench --bench"),
                ("diff", "workbench --diff-bench"),
                ("status", "workbench --status-bench"),
                ("uigraph", "ui-graph --bench"),
            ];
            names
                .iter()
                .filter_map(|(k, label)| {
                    self.suite_peaks
                        .get(k)
                        .map(|mb| format!("{label} {mb:.1} MB"))
                })
                .collect::<Vec<_>>()
                .join("；")
        };

        if let Some(bytes) = self.peak.bytes {
            self.samples.push(Sample::measured(
                "rss_peak_mb",
                label,
                "MB",
                bytes_to_mb(bytes),
                "rss_max_mb",
                src,
                &format!(
                    "峰值来自 {}；各场景峰值：{suite_summary}；系统接口 {api}；总 WorkingSet/VmRSS 含 mmap pack/idx 文件页缓存（OS 可回收），私有口径见 rss_private_peak_mb",
                    self.peak.source
                ),
            ));
        } else if !rss::supported() {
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

        let priv_label = "UI bench 运行期峰值私有内存（私有工作集上界，不含文件页缓存）";
        let priv_api = if cfg!(target_os = "windows") {
            "PrivateUsage 私有提交字节（Windows 内核 PeakPrivateUsage 峰值，≥私有常驻工作集）"
        } else {
            "/proc/<pid>/status RssAnon（匿名常驻页）"
        };
        if !rss::private_supported() {
            self.samples.push(Sample::skipped(
                "rss_private_peak_mb",
                priv_label,
                "MB",
                "rss_private_max_mb",
                src,
                "当前平台未实现私有内存口径（Windows PrivateUsage / Linux RssAnon）",
            ));
        } else if let Some(bytes) = self.peak_private.bytes {
            self.samples.push(
                Sample::measured(
                    "rss_private_peak_mb",
                    priv_label,
                    "MB",
                    bytes_to_mb(bytes),
                    "rss_private_max_mb",
                    src,
                    &format!(
                        "峰值来自 {}；口径 {priv_api}；各场景峰值总 RSS：{suite_summary}",
                        self.peak_private.source
                    ),
                )
                .with_target_note("§6.4 常规工作集（不含已缓存文件 buffer）取私有口径，300 MB 为 300–500 MB 区间下沿"),
            );
        } else if ui_runs_attempted {
            self.samples.push(Sample::missing(
                "rss_private_peak_mb",
                priv_label,
                "MB",
                "rss_private_max_mb",
                src,
                "UI bench 已启动但未采到私有内存数据",
            ));
        } else {
            self.samples.push(Sample::skipped(
                "rss_private_peak_mb",
                priv_label,
                "MB",
                "rss_private_max_mb",
                src,
                "未运行 UI bench（二进制或夹具缺失，或未选择对应 suite）",
            ));
        }

        let mut max_priv_res: Option<(f64, &str)> = None;
        let mut max_mapped_res: Option<(f64, &str)> = None;
        for (source, bd) in &self.breakdowns {
            if let Some(p) = bd.private_resident_bytes {
                let mb = bytes_to_mb(p);
                if max_priv_res.is_none_or(|(cur, _)| mb > cur) {
                    max_priv_res = Some((mb, source.as_str()));
                }
            }
            if let Some(m) = bd.file_mapped_resident_bytes {
                let mb = bytes_to_mb(m);
                if max_mapped_res.is_none_or(|(cur, _)| mb > cur) {
                    max_mapped_res = Some((mb, source.as_str()));
                }
            }
        }
        if let Some((mb, source)) = max_priv_res {
            self.samples.push(Sample::info(
                "rss_private_resident_max_mb",
                "bench 结束快照私有常驻内存最大值（信息）",
                "MB",
                mb,
                src,
                &format!(
                    "快照最高值来自 {source}（各 run 报告后 QueryWorkingSetEx / smaps_rollup）"
                ),
            ));
        }
        if let Some((mb, source)) = max_mapped_res {
            self.samples.push(Sample::info(
                "rss_file_mapped_snapshot_max_mb",
                "bench 结束快照文件映射常驻页最大值（MEM_MAPPED，含 pack/idx，信息）",
                "MB",
                mb,
                src,
                &format!(
                    "快照最高值来自 {source}；文件映射页属于 OS 页缓存、可回收，不计入私有工作集"
                ),
            ));
        }
        info_if_present(
            &mut self.samples,
            "graph_peak_rss_mb",
            "ui-workbench --bench 各次峰值 RSS 最大值（信息）",
            "MB",
            src,
            self.suite_peaks.get("graph").copied(),
            "总 WorkingSet（含 mmap 页缓存），用于按场景定位 RSS 峰值",
        );
        info_if_present(
            &mut self.samples,
            "diff_peak_rss_mb",
            "ui-workbench --diff-bench 峰值 RSS（信息）",
            "MB",
            src,
            self.suite_peaks.get("diff").copied(),
            "总 WorkingSet",
        );
        info_if_present(
            &mut self.samples,
            "status_peak_rss_mb",
            "ui-workbench --status-bench 峰值 RSS（信息）",
            "MB",
            src,
            self.suite_peaks.get("status").copied(),
            "总 WorkingSet",
        );
        info_if_present(
            &mut self.samples,
            "uigraph_peak_rss_mb",
            "ui-graph --bench 峰值 RSS（信息）",
            "MB",
            src,
            self.suite_peaks.get("uigraph").copied(),
            "总 WorkingSet（含 mmap 页缓存）",
        );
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
                let csv_path = self.report_dir.join("soak-rss-samples.csv");
                let csv_note = match fs::write(&csv_path, render_soak_csv(&soak.samples)) {
                    Ok(()) => format!("完整逐点序列已写入 {}", csv_path.display()),
                    Err(e) => {
                        let msg = format!("写入 {} 失败: {e}", csv_path.display());
                        self.warnings.push(format!("soak CSV 写出失败：{msg}"));
                        msg
                    }
                };
                let (_, end_priv_res, end_mapped_res, end_img_res) = soak
                    .end_breakdown
                    .map(|b| b.to_mb_parts())
                    .unwrap_or((0.0, None, None, None));
                let breakdown_note = match (soak.baseline_breakdown, soak.end_breakdown) {
                    (Some(start_bd), Some(end_bd)) => {
                        format!(
                            "首尾工作集快照：起点 [{}] → 终点 [{}]",
                            start_bd.describe(),
                            end_bd.describe()
                        )
                    }
                    _ => "首尾工作集构成快照未采集（当前平台不支持或进程已退出）".to_string(),
                };
                if let Some(slope) = soak.slope_mb_per_min {
                    metrics.insert("rss_slope_mb_per_min".to_string(), slope);
                }
                if let Some(robust) = soak.robust_growth_mb {
                    metrics.insert("rss_robust_growth_mb".to_string(), robust);
                }
                if let Some(ppeak) = soak.peak_private_bytes {
                    metrics.insert("private_peak_mb".to_string(), bytes_to_mb(ppeak));
                }
                self.runs.push(RunRecord {
                    suite: "soak".to_string(),
                    mode: "idle RSS soak (normal mode, no --bench)".to_string(),
                    argv,
                    exit_code: early,
                    success: early.is_none() && soak.samples.len() >= 2,
                    timed_out: false,
                    killed_after_done: early.is_none(),
                    duration_ms: soak.duration_ms,
                    peak_rss_mb: soak.peak_rss_bytes.map(bytes_to_mb),
                    peak_private_mb: soak.peak_private_bytes.map(bytes_to_mb),
                    end_private_resident_mb: end_priv_res,
                    end_file_mapped_resident_mb: end_mapped_res,
                    end_image_resident_mb: end_img_res,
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
                                "{}；静置 {} s（实际 {:.1}s），采样 {} 次（每 {} ms），峰值私有内存 {} MB；{}；{}；{}",
                                self.fixture_suffix(self.repo_path),
                                seconds,
                                soak.duration_ms / 1000.0,
                                soak.samples.len(),
                                self.budget.general.soak_sample_interval_ms,
                                soak.peak_private_bytes
                                    .map(|b| format!("{:.1}", bytes_to_mb(b)))
                                    .unwrap_or_else(|| "—".to_string()),
                                breakdown_note,
                                csv_note,
                                "总 WorkingSet 含 mmap pack/idx 页缓存，私有增长见 soak_private_*",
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
                            "长驻内存静置 RSS 增长（末次-5s基线端点差）",
                            "MB",
                            growth,
                            "soak_rss_growth_mb",
                            src,
                            &format!(
                                "采样 {} 次；端点增长 = 末次 - 基线（{}）；窗口中位数差 {:.2} MB；OLS 斜率 {} MB/min；端点差受瞬时采样值影响，稳定泄漏判断同时参考窗口差与斜率",
                                soak.samples.len(),
                                if soak.duration_ms > 10_000.0 {
                                    ">=5s 首次采样"
                                } else {
                                    "中点后首次采样"
                                },
                                soak.robust_growth_mb.unwrap_or(0.0),
                                soak.slope_mb_per_min
                                    .map(|v| format!("{v:.4}"))
                                    .unwrap_or_else(|| "—".to_string()),
                            ),
                        ));
                    }
                    None => self.push_soak_missing(src, "静置采样点不足（<2），无法计算 RSS 增长"),
                }
                if let Some(p_growth) = soak.private_growth_mb {
                    self.samples.push(Sample::info(
                        "soak_private_growth_mb",
                        "长驻内存静置私有内存端点增长（信息，不含 mmap 页缓存）",
                        "MB",
                        p_growth,
                        src,
                        &format!(
                            "私有口径 {}；端点差 {:.2} MB，窗口中位数差 {} MB，OLS 斜率 {} MB/min；峰值私有 {} MB；{}",
                            if cfg!(target_os = "windows") {
                                "PrivateUsage 私有提交字节"
                            } else {
                                "RssAnon 匿名常驻页"
                            },
                            p_growth,
                            soak.private_robust_growth_mb
                                .map(|v| format!("{v:.2}"))
                                .unwrap_or_else(|| "—".to_string()),
                            soak.private_slope_mb_per_min
                                .map(|v| format!("{v:.4}"))
                                .unwrap_or_else(|| "—".to_string()),
                            soak.peak_private_bytes
                                .map(|b| format!("{:.1}", bytes_to_mb(b)))
                                .unwrap_or_else(|| "—".to_string()),
                            csv_note
                        ),
                    ));
                }
                if let Some(r) = soak.robust_growth_mb {
                    self.samples.push(Sample::info(
                        "soak_rss_robust_growth_mb",
                        "长驻内存静置 RSS 窗口中位数增长（信息，抗端点毛刺）",
                        "MB",
                        r,
                        src,
                        &format!(
                            "基线窗口中位数 → 尾窗口中位数之差（{}）",
                            if soak.duration_ms >= 120_000.0 {
                                "基线 5–65s，尾窗口末 60s"
                            } else {
                                "短采样：首 1/4 样本 → 末 1/4 样本"
                            }
                        ),
                    ));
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
            "长驻内存静置 RSS 增长（末次-5s基线端点差）",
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
            "长驻内存静置 RSS 增长（末次-5s基线端点差）",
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoakSample {
    pub elapsed_ms: f64,
    pub rss_bytes: u64,
    pub private_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrowthStats {
    pub endpoint_growth_mb: f64,
    pub robust_growth_mb: f64,
    pub slope_mb_per_min: f64,
}

/// 纯函数：由 `(elapsed_ms, value_mb)` 序列计算端点增长、窗口中位数差与 OLS 斜率。
/// - 端点增长：末点 - 基线点（时长 >10s 时基线为 >=5s 首样本，否则中点后首样本），与旧口径一致；
/// - 窗口中位数差：时长 >=120s 时取 5–65s 基线窗口与末 60s 尾窗口中位数之差，短采样取首/末 1/4 样本中位数之差；
/// - OLS 斜率：基线点之后所有样本的一元线性回归斜率，单位 MB/分钟。
pub fn compute_growth_stats(points: &[(f64, f64)], duration_ms: f64) -> Option<GrowthStats> {
    if points.len() < 2 || !duration_ms.is_finite() || duration_ms <= 0.0 {
        return None;
    }
    let baseline_idx = if duration_ms > 10_000.0 {
        points.iter().position(|(ms, _)| *ms >= 5000.0).unwrap_or(0)
    } else {
        points
            .iter()
            .position(|(ms, _)| *ms >= duration_ms / 2.0)
            .unwrap_or(0)
    };
    let endpoint_growth_mb = points[points.len() - 1].1 - points[baseline_idx].1;

    let (base_vals, tail_vals): (Vec<f64>, Vec<f64>) = if duration_ms >= 120_000.0 {
        let b: Vec<f64> = points
            .iter()
            .filter(|(ms, _)| *ms >= 5_000.0 && *ms < 65_000.0)
            .map(|(_, v)| *v)
            .collect();
        let t: Vec<f64> = points
            .iter()
            .filter(|(ms, _)| *ms >= (duration_ms - 60_000.0).max(5_000.0))
            .map(|(_, v)| *v)
            .collect();
        if b.is_empty() || t.is_empty() {
            return None;
        }
        (b, t)
    } else {
        let q = (points.len() / 4).max(1);
        (
            points[..q].iter().map(|(_, v)| *v).collect(),
            points[points.len() - q..].iter().map(|(_, v)| *v).collect(),
        )
    };
    let robust_growth_mb = median(&tail_vals)? - median(&base_vals)?;

    let xs: Vec<f64> = points[baseline_idx..].iter().map(|(ms, _)| *ms).collect();
    let ys: Vec<f64> = points[baseline_idx..].iter().map(|(_, v)| *v).collect();
    let slope_mb_per_min = if xs.len() >= 2 {
        let mx = mean(&xs)?;
        let my = mean(&ys)?;
        let sxx: f64 = xs.iter().map(|x| (x - mx) * (x - mx)).sum();
        if sxx > 0.0 {
            let sxy: f64 = xs
                .iter()
                .zip(ys.iter())
                .map(|(x, y)| (x - mx) * (y - my))
                .sum();
            sxy / sxx * 60_000.0
        } else {
            0.0
        }
    } else {
        0.0
    };
    Some(GrowthStats {
        endpoint_growth_mb,
        robust_growth_mb,
        slope_mb_per_min,
    })
}

/// 将静置采样逐点序列渲染为 CSV（elapsed_ms, rss_mb, private_mb；无私有数据时留空）。
pub fn render_soak_csv(samples: &[SoakSample]) -> String {
    let mut out = String::from("elapsed_ms,rss_mb,private_mb\n");
    for s in samples {
        let priv_col = s
            .private_bytes
            .map(|b| format!("{:.3}", bytes_to_mb(b)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{:.0},{:.3},{priv_col}",
            s.elapsed_ms,
            bytes_to_mb(s.rss_bytes)
        );
    }
    out
}

#[derive(Debug, Default)]
struct SoakResult {
    samples: Vec<SoakSample>,
    duration_ms: f64,
    peak_rss_bytes: Option<u64>,
    max_rss_bytes: Option<u64>,
    growth_mb: Option<f64>,
    robust_growth_mb: Option<f64>,
    slope_mb_per_min: Option<f64>,
    peak_private_bytes: Option<u64>,
    private_growth_mb: Option<f64>,
    private_robust_growth_mb: Option<f64>,
    private_slope_mb_per_min: Option<f64>,
    early_exit_code: Option<i32>,
    baseline_breakdown: Option<WorkingSetBreakdown>,
    end_breakdown: Option<WorkingSetBreakdown>,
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
    proctree::prepare_command(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", program.display()))?;
    let tree = proctree::ChildTree::bind(&child);
    let pid = child.id();
    let start = Instant::now();
    let deadline = start + duration;
    let duration_target_ms = duration.as_secs_f64() * 1000.0;
    let warmup_ms = (duration_target_ms / 2.0).min(5000.0);
    let mut samples: Vec<SoakSample> = Vec::new();
    let mut early_exit_code: Option<i32> = None;
    let mut baseline_breakdown: Option<WorkingSetBreakdown> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                early_exit_code = Some(status.code().unwrap_or(-1));
                break;
            }
            Ok(None) => {}
            Err(err) => {
                tree.kill_tree_and_wait(&mut child, false);
                return Err(format!("等待 {} 失败: {err}", program.display()));
            }
        }
        let now = Instant::now();
        let elapsed_ms = now.duration_since(start).as_secs_f64() * 1000.0;
        if let Some(mem) = rss::sample_memory(pid) {
            samples.push(SoakSample {
                elapsed_ms,
                rss_bytes: mem.rss_bytes,
                private_bytes: mem.private_bytes,
            });
            if baseline_breakdown.is_none() && elapsed_ms >= warmup_ms {
                baseline_breakdown = rss::sample_working_set_breakdown(pid);
            }
        }
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        let sleep_for = interval.min(remaining).max(Duration::from_millis(10));
        thread::sleep(sleep_for);
    }
    let end_breakdown = if early_exit_code.is_none() {
        rss::sample_working_set_breakdown(pid)
    } else {
        None
    };
    if early_exit_code.is_none() {
        tree.kill_tree_and_wait(&mut child, false);
    } else {
        tree.kill_tree_and_wait(&mut child, true);
    }
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let peak_rss_bytes = samples.iter().map(|s| s.rss_bytes).max();
    let max_rss_bytes = peak_rss_bytes;
    let rss_points: Vec<(f64, f64)> = samples
        .iter()
        .map(|s| (s.elapsed_ms, bytes_to_mb(s.rss_bytes)))
        .collect();
    let rss_stats = compute_growth_stats(&rss_points, duration_ms);
    let private_points: Vec<(f64, f64)> = samples
        .iter()
        .filter_map(|s| s.private_bytes.map(|b| (s.elapsed_ms, bytes_to_mb(b))))
        .collect();
    let priv_stats = compute_growth_stats(&private_points, duration_ms);
    let peak_private_bytes = samples.iter().filter_map(|s| s.private_bytes).max();
    Ok(SoakResult {
        samples,
        duration_ms,
        peak_rss_bytes,
        max_rss_bytes,
        growth_mb: rss_stats.map(|s| s.endpoint_growth_mb),
        robust_growth_mb: rss_stats.map(|s| s.robust_growth_mb),
        slope_mb_per_min: rss_stats.map(|s| s.slope_mb_per_min),
        peak_private_bytes,
        private_growth_mb: priv_stats.map(|s| s.endpoint_growth_mb),
        private_robust_growth_mb: priv_stats.map(|s| s.robust_growth_mb),
        private_slope_mb_per_min: priv_stats.map(|s| s.slope_mb_per_min),
        early_exit_code,
        baseline_breakdown,
        end_breakdown,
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
    if let Some(hz) = opts.refresh_hz {
        budget
            .set_general("refresh_hz", &hz.to_string())
            .map_err(|e| format!("--refresh-hz {hz}: {e}"))?;
    }
    let refresh = display::resolve_refresh_hz(budget.general.refresh_hz);
    let mut eval_budget = budget.clone();
    let vsync_adj: Option<VsyncAdjustment> = refresh.effective_hz.and_then(|hz| {
        display::apply_vsync_adjustment(&mut eval_budget.limits, &budget.general, hz)
    });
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
        "长驻内存 §6.4 完整 10 分钟静置需 --soak-seconds 600（或别名 --idle-sample 600）；默认跳过，未跑时表格标「跳过」。"
            .to_string(),
    );
    notes.push(
        "长驻内存口径：rss_peak_mb 保留总 WorkingSet/VmRSS 峰值硬门禁（含 gix mmap 的 pack/idx 文件页缓存，属于 OS 可回收页）；rss_private_peak_mb 为私有内存硬门禁（Windows PrivateUsage / Linux RssAnon，上限取 rss_private_max_mb，不含文件页缓存），各 run 另附报告后工作集构成快照（私有常驻 / MEM_MAPPED 文件映射 / MEM_IMAGE 镜像）。"
            .to_string(),
    );
    notes.push(format!("刷新率判定：{}", refresh.describe()));
    if let Some(adj) = &vsync_adj {
        notes.push(adj.summary_note.clone());
    } else {
        notes.push(
            "未启用 vsync 等效阈值（刷新率未知、>=120Hz 或 refresh_adaptive=false）：滚动与缓存首帧阈值严格取配置原值，不做自动放宽。"
                .to_string(),
        );
    }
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

    let report_dir = opts
        .report_dir
        .unwrap_or_else(|| PathBuf::from("target/perf-gate"));
    fs::create_dir_all(&report_dir)
        .map_err(|e| format!("创建报告目录 {} 失败: {e}", report_dir.display()))?;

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
        peak_private: PeakTracker::default(),
        suite_peaks: BTreeMap::new(),
        breakdowns: Vec::new(),
        warnings: Vec::new(),
        report_dir: &report_dir,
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

    let mut samples = std::mem::take(&mut gate.samples);
    let runs = std::mem::take(&mut gate.runs);
    notes.extend(gate.warnings.iter().cloned());
    if let Some(adj) = &vsync_adj {
        for sample in samples.iter_mut() {
            if let Some(key) = sample.limit_key.as_deref()
                && let Some(note) = adj.notes_by_limit_key.get(key)
            {
                sample.target_note = Some(note.clone());
            }
        }
    }
    let rows = evaluate(samples, &eval_budget, &policy);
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
    fn growth_stats_constant_linear_and_short_runs() {
        assert!(compute_growth_stats(&[], 10_000.0).is_none());
        assert!(compute_growth_stats(&[(0.0, 1.0)], 10_000.0).is_none());
        // 600s 线性增长：1s +0.01 MB → 每分钟 +0.6 MB；端点差 ≈ 尾-基线。
        let linear: Vec<(f64, f64)> = (0..=600)
            .map(|s| (s as f64 * 1000.0, 450.0 + s as f64 * 0.01))
            .collect();
        let st = compute_growth_stats(&linear, 600_000.0).expect("linear stats");
        assert!((st.slope_mb_per_min - 0.6).abs() < 1e-9, "{st:?}");
        // 基线窗口 5..64s 共 60 点中位数 = (450.34+450.35)/2 = 450.345；尾窗口 540..=600s 中位数 t=570 → 455.70，差 5.355。
        assert!((st.robust_growth_mb - 5.355).abs() < 1e-9, "{st:?}");
        assert!((st.endpoint_growth_mb - 5.95).abs() < 1e-6);
        // 完全稳定：增长与斜率均 ≈ 0。
        let flat: Vec<(f64, f64)> = (0..=600).map(|s| (s as f64 * 1000.0, 448.0)).collect();
        let st_flat = compute_growth_stats(&flat, 600_000.0).unwrap();
        assert!(st_flat.endpoint_growth_mb.abs() < 1e-9);
        assert!(st_flat.robust_growth_mb.abs() < 1e-9);
        assert!(st_flat.slope_mb_per_min.abs() < 1e-9);
        // 短采样 <10s 取中点后首样本做端点基线。
        let short: Vec<(f64, f64)> = (0..=60)
            .map(|i| (i as f64 * 100.0, 100.0 + i as f64))
            .collect();
        let st_short = compute_growth_stats(&short, 6_000.0).unwrap();
        assert!((st_short.endpoint_growth_mb - 30.0).abs() < 1e-9);
    }

    #[test]
    fn soak_csv_has_header_and_rows() {
        let samples = vec![
            SoakSample {
                elapsed_ms: 0.0,
                rss_bytes: 100 * 1024 * 1024,
                private_bytes: Some(50 * 1024 * 1024),
            },
            SoakSample {
                elapsed_ms: 1000.0,
                rss_bytes: 101 * 1024 * 1024,
                private_bytes: None,
            },
        ];
        let csv = render_soak_csv(&samples);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "elapsed_ms,rss_mb,private_mb");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "0,100.000,50.000");
        assert_eq!(lines[2], "1000,101.000,");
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

    #[test]
    fn run_command_reaps_grandchildren_holding_stdout_pipes() {
        // 回归测试（issue #129 实测卡死 10 分钟以上）：孙进程继承 stdout 睡眠 30s，
        // 父进程输出 done 后 runner 必须杀掉整棵进程树，让 reader 收到 EOF 自然结束
        // （readers_detached=false 证明不是靠 2s 有界 detach 跳过，而是孙进程真的被回收）。
        let opts = RunOpts {
            timeout: Duration::from_secs(15),
            rss_interval: Duration::from_millis(50),
            stop_marker: Some("BENCH done".to_string()),
            done_grace: Duration::from_millis(100),
        };
        let start = Instant::now();
        let res = if cfg!(target_os = "windows") {
            let script = "Start-Process -FilePath powershell -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 30' -NoNewWindow; Write-Output 'BENCH done'; Start-Sleep -Seconds 30";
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
            let script = "(sleep 30) & echo 'BENCH done'; exec sleep 30";
            run_command(
                Path::new("sh"),
                &["-c".to_string(), script.to_string()],
                &opts,
            )
        }
        .expect("spawn grandchild pipe script");
        assert!(res.killed_after_done, "should stop after marker");
        assert!(res.stdout.contains("BENCH done"));
        assert!(
            !res.readers_detached,
            "孙进程持有 stdout 管道未随树杀关闭（reader 超时 detach）"
        );
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "树杀+管道回收耗时不应接近孙进程寿命，实测 {:?}",
            start.elapsed()
        );
    }
}
