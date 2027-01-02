//! 预算配置：内置 budget.toml + 外部 TOML 叠加 + 环境变量/命令行覆盖。
//!
//! 零第三方依赖：实现 docs/plan.md §6.4 所需的 TOML 子集（[section] / key = value /
//! 注释），配置键集合固定且未知键报错，避免拼写错误静默失效。

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// 内置默认预算（与 crates/perf-gate/budget.toml 同源）。
pub const DEFAULT_BUDGET_TOML: &str = include_str!("../budget.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Linux => "linux",
        }
    }

    /// §6.4 冷启动阈值按平台选择。
    pub fn cold_start_limit_key(self) -> &'static str {
        match self {
            Self::Windows => "cold_start_ms_windows",
            Self::Macos => "cold_start_ms_macos",
            Self::Linux => "cold_start_ms_linux",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// 实测 <= 阈值
    Max,
    /// 实测 >= 阈值
    Min,
}

impl Direction {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Max => "≤",
            Self::Min => "≥",
        }
    }

    pub fn passes(self, actual: f64, limit: f64) -> bool {
        match self {
            Self::Max => actual <= limit,
            Self::Min => actual >= limit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitSpec {
    pub value: f64,
    pub direction: Direction,
}

impl LimitSpec {
    /// 对阈值应用松弛：上限乘倍数、下限除倍数（`relax > 0`）。
    pub fn relaxed(self, factor: f64) -> Self {
        let value = match self.direction {
            Direction::Max => self.value * factor,
            Direction::Min => self.value / factor,
        };
        Self {
            value,
            direction: self.direction,
        }
    }
}

pub const GENERAL_KEYS: &[&str] = &[
    "cold_runs",
    "graph_max_count",
    "rss_sample_interval_ms",
    "process_timeout_seconds",
    "soak_seconds",
    "soak_sample_interval_ms",
    "refresh_hz",
    "refresh_adaptive",
    "vsync_p99_slack_factor",
    "vsync_fps_ratio",
    "ci_relax_multiplier",
    "watcher_write_seconds",
    "watcher_writes_per_round",
    "watcher_round_pause_ms",
    "small_commits",
    "small_files",
];

pub const LIMIT_KEYS: &[&str] = &[
    "cold_start_ms_macos",
    "cold_start_ms_windows",
    "cold_start_ms_linux",
    "graph_first_paint_ms",
    "scroll_fps_min",
    "scroll_p99_ms",
    "commit_switch_ms",
    "commit_switch_cached_ms",
    "large_diff_skeleton_ms",
    "large_diff_scroll_p99_ms",
    "large_diff_scroll_fps_min",
    "status_load_ms",
    "status_scroll_p99_ms",
    "status_scroll_fps_min",
    "watcher_min_refresh_gap_ms",
    "watcher_batches_per_sec_max",
    "rss_max_mb",
    "rss_private_max_mb",
    "soak_rss_max_mb",
    "soak_rss_growth_mb",
    "uigraph_first_paint_ms",
    "uigraph_scroll_p99_ms",
    "uigraph_scroll_fps_min",
];

#[derive(Debug, Clone, PartialEq)]
pub struct General {
    pub cold_runs: u32,
    pub graph_max_count: usize,
    pub rss_sample_interval_ms: u64,
    pub process_timeout_seconds: u64,
    pub soak_seconds: u64,
    pub soak_sample_interval_ms: u64,
    /// 显示器刷新率（Hz）；0 = 自动检测（当前仅 Windows 支持主显示器检测）。
    pub refresh_hz: u64,
    /// 当刷新率已知且低于 120Hz 时，是否按 vsync 帧周期等价换算滚动/首帧预算。
    pub refresh_adaptive: bool,
    /// 60Hz 等低刷新率屏 p99/缓存首帧上限 = max(§6.4 基准, 该系数 × 帧周期 ms)。
    pub vsync_p99_slack_factor: f64,
    /// 低刷新率屏 FPS 下限 = min(§6.4 基准, 该比例 × refresh_hz)。
    pub vsync_fps_ratio: f64,
    pub ci_relax_multiplier: f64,
    pub watcher_write_seconds: u64,
    pub watcher_writes_per_round: u64,
    pub watcher_round_pause_ms: u64,
    pub small_commits: usize,
    pub small_files: usize,
}

impl Default for General {
    fn default() -> Self {
        Self {
            cold_runs: 10,
            graph_max_count: 100_000,
            rss_sample_interval_ms: 200,
            process_timeout_seconds: 600,
            soak_seconds: 0,
            soak_sample_interval_ms: 1000,
            refresh_hz: 0,
            refresh_adaptive: true,
            vsync_p99_slack_factor: 1.2,
            vsync_fps_ratio: 0.98,
            ci_relax_multiplier: 1.5,
            watcher_write_seconds: 6,
            watcher_writes_per_round: 500,
            watcher_round_pause_ms: 20,
            small_commits: 2000,
            small_files: 2000,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub cold_start_ms_macos: f64,
    pub cold_start_ms_windows: f64,
    pub cold_start_ms_linux: f64,
    pub graph_first_paint_ms: f64,
    pub scroll_fps_min: f64,
    pub scroll_p99_ms: f64,
    pub commit_switch_ms: f64,
    pub commit_switch_cached_ms: f64,
    pub large_diff_skeleton_ms: f64,
    pub large_diff_scroll_p99_ms: f64,
    pub large_diff_scroll_fps_min: f64,
    pub status_load_ms: f64,
    pub status_scroll_p99_ms: f64,
    pub status_scroll_fps_min: f64,
    pub watcher_min_refresh_gap_ms: f64,
    pub watcher_batches_per_sec_max: f64,
    pub rss_max_mb: f64,
    /// UI bench 峰值私有内存上限（Windows PrivateUsage 提交字节 / Linux RssAnon）。
    /// 默认 300 MB，取 §6.4「常规工作集 300–500 MB」下沿，严于原 RSS 上限。
    pub rss_private_max_mb: f64,
    pub soak_rss_max_mb: f64,
    pub soak_rss_growth_mb: f64,
    pub uigraph_first_paint_ms: f64,
    pub uigraph_scroll_p99_ms: f64,
    pub uigraph_scroll_fps_min: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            cold_start_ms_macos: 250.0,
            cold_start_ms_windows: 450.0,
            cold_start_ms_linux: 400.0,
            graph_first_paint_ms: 300.0,
            scroll_fps_min: 110.0,
            scroll_p99_ms: 16.0,
            commit_switch_ms: 80.0,
            commit_switch_cached_ms: 16.0,
            large_diff_skeleton_ms: 150.0,
            large_diff_scroll_p99_ms: 16.0,
            large_diff_scroll_fps_min: 110.0,
            status_load_ms: 3000.0,
            status_scroll_p99_ms: 16.0,
            status_scroll_fps_min: 110.0,
            watcher_min_refresh_gap_ms: 500.0,
            watcher_batches_per_sec_max: 2.0,
            rss_max_mb: 500.0,
            rss_private_max_mb: 300.0,
            soak_rss_max_mb: 500.0,
            soak_rss_growth_mb: 50.0,
            uigraph_first_paint_ms: 300.0,
            uigraph_scroll_p99_ms: 16.0,
            uigraph_scroll_fps_min: 110.0,
        }
    }
}

impl Limits {
    pub fn get(&self, key: &str) -> Option<LimitSpec> {
        let (value, direction) = match key {
            "cold_start_ms_macos" => (self.cold_start_ms_macos, Direction::Max),
            "cold_start_ms_windows" => (self.cold_start_ms_windows, Direction::Max),
            "cold_start_ms_linux" => (self.cold_start_ms_linux, Direction::Max),
            "graph_first_paint_ms" => (self.graph_first_paint_ms, Direction::Max),
            "scroll_fps_min" => (self.scroll_fps_min, Direction::Min),
            "scroll_p99_ms" => (self.scroll_p99_ms, Direction::Max),
            "commit_switch_ms" => (self.commit_switch_ms, Direction::Max),
            "commit_switch_cached_ms" => (self.commit_switch_cached_ms, Direction::Max),
            "large_diff_skeleton_ms" => (self.large_diff_skeleton_ms, Direction::Max),
            "large_diff_scroll_p99_ms" => (self.large_diff_scroll_p99_ms, Direction::Max),
            "large_diff_scroll_fps_min" => (self.large_diff_scroll_fps_min, Direction::Min),
            "status_load_ms" => (self.status_load_ms, Direction::Max),
            "status_scroll_p99_ms" => (self.status_scroll_p99_ms, Direction::Max),
            "status_scroll_fps_min" => (self.status_scroll_fps_min, Direction::Min),
            "watcher_min_refresh_gap_ms" => (self.watcher_min_refresh_gap_ms, Direction::Min),
            "watcher_batches_per_sec_max" => (self.watcher_batches_per_sec_max, Direction::Max),
            "rss_max_mb" => (self.rss_max_mb, Direction::Max),
            "rss_private_max_mb" => (self.rss_private_max_mb, Direction::Max),
            "soak_rss_max_mb" => (self.soak_rss_max_mb, Direction::Max),
            "soak_rss_growth_mb" => (self.soak_rss_growth_mb, Direction::Max),
            "uigraph_first_paint_ms" => (self.uigraph_first_paint_ms, Direction::Max),
            "uigraph_scroll_p99_ms" => (self.uigraph_scroll_p99_ms, Direction::Max),
            "uigraph_scroll_fps_min" => (self.uigraph_scroll_fps_min, Direction::Min),
            _ => return None,
        };
        Some(LimitSpec { value, direction })
    }

    pub fn set(&mut self, key: &str, value: f64) -> Result<(), String> {
        if !value.is_finite() {
            return Err(format!("阈值 {key} 必须为有限数值"));
        }
        if value <= 0.0 {
            return Err(format!("阈值 {key} 必须 > 0，收到 {value}"));
        }
        match key {
            "cold_start_ms_macos" => self.cold_start_ms_macos = value,
            "cold_start_ms_windows" => self.cold_start_ms_windows = value,
            "cold_start_ms_linux" => self.cold_start_ms_linux = value,
            "graph_first_paint_ms" => self.graph_first_paint_ms = value,
            "scroll_fps_min" => self.scroll_fps_min = value,
            "scroll_p99_ms" => self.scroll_p99_ms = value,
            "commit_switch_ms" => self.commit_switch_ms = value,
            "commit_switch_cached_ms" => self.commit_switch_cached_ms = value,
            "large_diff_skeleton_ms" => self.large_diff_skeleton_ms = value,
            "large_diff_scroll_p99_ms" => self.large_diff_scroll_p99_ms = value,
            "large_diff_scroll_fps_min" => self.large_diff_scroll_fps_min = value,
            "status_load_ms" => self.status_load_ms = value,
            "status_scroll_p99_ms" => self.status_scroll_p99_ms = value,
            "status_scroll_fps_min" => self.status_scroll_fps_min = value,
            "watcher_min_refresh_gap_ms" => self.watcher_min_refresh_gap_ms = value,
            "watcher_batches_per_sec_max" => self.watcher_batches_per_sec_max = value,
            "rss_max_mb" => self.rss_max_mb = value,
            "rss_private_max_mb" => self.rss_private_max_mb = value,
            "soak_rss_max_mb" => self.soak_rss_max_mb = value,
            "soak_rss_growth_mb" => self.soak_rss_growth_mb = value,
            "uigraph_first_paint_ms" => self.uigraph_first_paint_ms = value,
            "uigraph_scroll_p99_ms" => self.uigraph_scroll_p99_ms = value,
            "uigraph_scroll_fps_min" => self.uigraph_scroll_fps_min = value,
            other => return Err(format!("未知阈值键: {other}")),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Budget {
    pub general: General,
    pub limits: Limits,
}

impl Budget {
    /// 默认预算 = 内置 budget.toml（防止代码默认值与文件漂移）。
    pub fn embedded() -> Result<Self, String> {
        let mut budget = Self::default();
        budget.overlay_toml(DEFAULT_BUDGET_TOML)?;
        Ok(budget)
    }

    /// 解析 TOML 子集并叠加到当前预算；未知 section/key 报错。
    pub fn overlay_toml(&mut self, text: &str) -> Result<(), String> {
        let entries = parse_toml_subset(text)?;
        for ((section, key), value) in entries {
            match section.as_str() {
                "general" => self.set_general(&key, &value)?,
                "limits" => {
                    let parsed = parse_f64(&value)?;
                    self.limits.set(&key, parsed)?;
                }
                other => {
                    return Err(format!(
                        "未知配置段 [{other}]（仅支持 [general] 与 [limits]）"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn set_general(&mut self, key: &str, raw: &str) -> Result<(), String> {
        match key {
            "cold_runs" => {
                let v = parse_u32(raw, key)?;
                if v == 0 {
                    return Err("cold_runs 必须 >= 1".to_string());
                }
                self.general.cold_runs = v;
            }
            "graph_max_count" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("graph_max_count 必须 >= 1".to_string());
                }
                self.general.graph_max_count = v as usize;
            }
            "rss_sample_interval_ms" => {
                self.general.rss_sample_interval_ms = parse_u64(raw, key)?.max(20);
            }
            "process_timeout_seconds" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("process_timeout_seconds 必须 >= 1".to_string());
                }
                self.general.process_timeout_seconds = v;
            }
            "soak_seconds" => {
                self.general.soak_seconds = parse_u64(raw, key)?;
            }
            "soak_sample_interval_ms" => {
                self.general.soak_sample_interval_ms = parse_u64(raw, key)?.max(50);
            }
            "refresh_hz" => {
                let v = parse_u64(raw, key)?;
                if v > 1000 {
                    return Err(format!("refresh_hz 超出合理范围（0..=1000），收到 {v}"));
                }
                self.general.refresh_hz = v;
            }
            "refresh_adaptive" => {
                self.general.refresh_adaptive = parse_bool(raw, key)?;
            }
            "vsync_p99_slack_factor" => {
                let v = parse_f64(raw)?;
                if !v.is_finite() || v < 1.0 || v > 10.0 {
                    return Err(format!(
                        "vsync_p99_slack_factor 必须在 [1, 10] 内（>=1 表示不小于帧周期本身），收到 {raw}"
                    ));
                }
                self.general.vsync_p99_slack_factor = v;
            }
            "vsync_fps_ratio" => {
                let v = parse_f64(raw)?;
                if !v.is_finite() || v <= 0.0 || v > 1.0 {
                    return Err(format!("vsync_fps_ratio 必须在 (0, 1] 内，收到 {raw}"));
                }
                self.general.vsync_fps_ratio = v;
            }
            "ci_relax_multiplier" => {
                let v = parse_f64(raw)?;
                if !v.is_finite() || v <= 0.0 {
                    return Err(format!("ci_relax_multiplier 必须 > 0，收到 {raw}"));
                }
                self.general.ci_relax_multiplier = v;
            }
            "watcher_write_seconds" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("watcher_write_seconds 必须 >= 1".to_string());
                }
                self.general.watcher_write_seconds = v;
            }
            "watcher_writes_per_round" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("watcher_writes_per_round 必须 >= 1".to_string());
                }
                self.general.watcher_writes_per_round = v;
            }
            "watcher_round_pause_ms" => {
                self.general.watcher_round_pause_ms = parse_u64(raw, key)?;
            }
            "small_commits" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("small_commits 必须 >= 1".to_string());
                }
                self.general.small_commits = v as usize;
            }
            "small_files" => {
                let v = parse_u64(raw, key)?;
                if v == 0 {
                    return Err("small_files 必须 >= 1".to_string());
                }
                self.general.small_files = v as usize;
            }
            other => return Err(format!("未知通用配置键: {other}")),
        }
        Ok(())
    }

    pub fn set_limit(&mut self, key: &str, raw: &str) -> Result<(), String> {
        let value = parse_f64(raw)?;
        self.limits.set(key, value)
    }

    /// 按 key 自动分派到 [general] 或 [limits]（CLI --set 用）。
    pub fn set_any(&mut self, key: &str, raw: &str) -> Result<(), String> {
        if GENERAL_KEYS.contains(&key) {
            self.set_general(key, raw)
        } else if LIMIT_KEYS.contains(&key) {
            self.set_limit(key, raw)
        } else {
            Err(format!("未知配置键: {key}"))
        }
    }

    /// 环境变量覆盖：通用键 BOSK_PERF_<KEY>，阈值键 BOSK_PERF_LIMIT_<KEY>。
    pub fn apply_env_overrides<F>(&mut self, lookup: F) -> Result<(), String>
    where
        F: Fn(&str) -> Option<String>,
    {
        for key in GENERAL_KEYS {
            let env_key = format!("BOSK_PERF_{}", key.to_ascii_uppercase());
            if let Some(raw) = lookup(&env_key) {
                self.set_general(key, raw.trim())?;
            }
        }
        for key in LIMIT_KEYS {
            let env_key = format!("BOSK_PERF_LIMIT_{}", key.to_ascii_uppercase());
            if let Some(raw) = lookup(&env_key) {
                self.set_limit(key, raw.trim())?;
            }
        }
        Ok(())
    }
}

fn parse_f64(raw: &str) -> Result<f64, String> {
    raw.trim()
        .parse::<f64>()
        .map_err(|_| format!("无法解析为数值: {raw:?}"))
}

fn parse_u64(raw: &str, key: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| format!("{key} 必须为非负整数，收到 {raw:?}"))
}

fn parse_u32(raw: &str, key: &str) -> Result<u32, String> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| format!("{key} 必须为非负整数，收到 {raw:?}"))
}

fn parse_bool(raw: &str, key: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "{key} 必须为布尔值（true/false 或 1/0），收到 {raw:?}"
        )),
    }
}

/// 解析极简 TOML：`[section]` 与 `key = value`，支持整行/行尾注释与引号字符串。
type TomlEntries = Vec<((String, String), String)>;

fn parse_toml_subset(text: &str) -> Result<TomlEntries, String> {
    let mut section = String::new();
    let mut out = Vec::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim();
            if name.is_empty() {
                return Err(format!("第 {line_no} 行：空配置段"));
            }
            section = name.to_ascii_lowercase();
            continue;
        }
        let Some((key_raw, value_raw)) = line.split_once('=') else {
            return Err(format!("第 {line_no} 行无法解析（缺少 '='）: {raw_line}"));
        };
        let key = key_raw.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(format!("第 {line_no} 行：空键名"));
        }
        if section.is_empty() {
            // 允许顶层 schema/version 元数据，其余键必须落在段内。
            if key == "schema" || key == "version" || key == "schema_version" {
                continue;
            }
            return Err(format!("第 {line_no} 行：键 {key} 不在任何 [section] 内"));
        }
        let value = unquote(value_raw.trim()).to_string();
        if value.is_empty() {
            return Err(format!("第 {line_no} 行：键 {key} 的值为空"));
        }
        out.push(((section.clone(), key), value));
    }
    Ok(out)
}

/// 去掉不在引号内的 `#` 注释。
fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

fn unquote(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// 供调试/错误消息使用：渲染当前预算为 TOML 片段（测试与 --print-config 备用）。
pub fn render_budget(budget: &Budget) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "[general]");
    let g = &budget.general;
    let _ = writeln!(s, "cold_runs = {}", g.cold_runs);
    let _ = writeln!(s, "graph_max_count = {}", g.graph_max_count);
    let _ = writeln!(s, "rss_sample_interval_ms = {}", g.rss_sample_interval_ms);
    let _ = writeln!(s, "process_timeout_seconds = {}", g.process_timeout_seconds);
    let _ = writeln!(s, "soak_seconds = {}", g.soak_seconds);
    let _ = writeln!(s, "soak_sample_interval_ms = {}", g.soak_sample_interval_ms);
    let _ = writeln!(s, "refresh_hz = {}", g.refresh_hz);
    let _ = writeln!(s, "refresh_adaptive = {}", g.refresh_adaptive);
    let _ = writeln!(s, "vsync_p99_slack_factor = {}", g.vsync_p99_slack_factor);
    let _ = writeln!(s, "vsync_fps_ratio = {}", g.vsync_fps_ratio);
    let _ = writeln!(s, "ci_relax_multiplier = {}", g.ci_relax_multiplier);
    let _ = writeln!(s, "watcher_write_seconds = {}", g.watcher_write_seconds);
    let _ = writeln!(
        s,
        "watcher_writes_per_round = {}",
        g.watcher_writes_per_round
    );
    let _ = writeln!(s, "watcher_round_pause_ms = {}", g.watcher_round_pause_ms);
    let _ = writeln!(s, "small_commits = {}", g.small_commits);
    let _ = writeln!(s, "small_files = {}", g.small_files);
    let _ = writeln!(s, "[limits]");
    let mut map = BTreeMap::new();
    for key in LIMIT_KEYS {
        if let Some(spec) = budget.limits.get(key) {
            map.insert(*key, spec.value);
        }
    }
    for (k, v) in map {
        let _ = writeln!(s, "{k} = {v}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_budget_matches_spec_table() {
        let budget = Budget::embedded().expect("embedded budget parses");
        assert_eq!(budget.general.cold_runs, 10);
        assert_eq!(budget.general.graph_max_count, 100_000);
        assert_eq!(budget.general.soak_seconds, 0);
        assert_eq!(budget.limits.cold_start_ms_macos, 250.0);
        assert_eq!(budget.limits.cold_start_ms_windows, 450.0);
        assert_eq!(budget.limits.cold_start_ms_linux, 400.0);
        assert_eq!(budget.limits.graph_first_paint_ms, 300.0);
        assert_eq!(budget.limits.scroll_fps_min, 110.0);
        assert_eq!(budget.limits.scroll_p99_ms, 16.0);
        assert_eq!(budget.limits.commit_switch_ms, 80.0);
        assert_eq!(budget.limits.commit_switch_cached_ms, 16.0);
        assert_eq!(budget.limits.large_diff_skeleton_ms, 150.0);
        assert_eq!(budget.limits.rss_max_mb, 500.0);
        assert_eq!(budget.limits.rss_private_max_mb, 300.0);
        assert_eq!(budget.limits.watcher_min_refresh_gap_ms, 500.0);
    }

    #[test]
    fn directions_match_key_semantics() {
        let limits = Limits::default();
        assert_eq!(
            limits.get("scroll_fps_min").unwrap().direction,
            Direction::Min
        );
        assert_eq!(
            limits.get("watcher_min_refresh_gap_ms").unwrap().direction,
            Direction::Min
        );
        assert_eq!(
            limits.get("scroll_p99_ms").unwrap().direction,
            Direction::Max
        );
        assert!(limits.get("does_not_exist").is_none());
    }

    #[test]
    fn overlay_rejects_unknown_keys_and_sections() {
        let mut budget = Budget::default();
        let err = budget
            .overlay_toml("[limits]\nno_such_limit = 1\n")
            .unwrap_err();
        assert!(err.contains("未知阈值键"));
        let err = budget.overlay_toml("[mystery]\nx = 1\n").unwrap_err();
        assert!(err.contains("未知配置段"));
        let err = budget
            .overlay_toml("[general]\ncold_runs = abc\n")
            .unwrap_err();
        assert!(err.contains("cold_runs"));
    }

    #[test]
    fn overlay_accepts_comments_and_quotes() {
        let mut budget = Budget::default();
        budget
            .overlay_toml(
                "# comment\n[general]\ncold_runs = 3 # 3 runs\n[limits]\ngraph_first_paint_ms = \"350\"\n",
            )
            .unwrap();
        assert_eq!(budget.general.cold_runs, 3);
        assert_eq!(budget.limits.graph_first_paint_ms, 350.0);
    }

    #[test]
    fn set_any_dispatches_general_and_limits() {
        let mut budget = Budget::default();
        budget.set_any("cold_runs", "4").unwrap();
        budget.set_any("scroll_p99_ms", "20").unwrap();
        assert_eq!(budget.general.cold_runs, 4);
        assert_eq!(budget.limits.scroll_p99_ms, 20.0);
        assert!(budget.set_any("nope", "1").is_err());
        assert!(budget.set_any("scroll_p99_ms", "0").is_err());
    }

    #[test]
    fn refresh_and_vsync_keys_validate_inputs() {
        let mut budget = Budget::default();
        budget.set_any("refresh_hz", "60").unwrap();
        assert_eq!(budget.general.refresh_hz, 60);
        assert!(budget.set_any("refresh_hz", "5000").is_err());
        budget.set_any("refresh_adaptive", "false").unwrap();
        assert!(!budget.general.refresh_adaptive);
        budget.set_any("refresh_adaptive", "1").unwrap();
        assert!(budget.general.refresh_adaptive);
        assert!(budget.set_any("refresh_adaptive", "maybe").is_err());
        budget.set_any("vsync_p99_slack_factor", "1.2").unwrap();
        assert!((budget.general.vsync_p99_slack_factor - 1.2).abs() < 1e-9);
        assert!(budget.set_any("vsync_p99_slack_factor", "0.9").is_err());
        budget.set_any("vsync_fps_ratio", "0.98").unwrap();
        assert!((budget.general.vsync_fps_ratio - 0.98).abs() < 1e-9);
        assert!(budget.set_any("vsync_fps_ratio", "1.5").is_err());
        budget.set_any("rss_private_max_mb", "280").unwrap();
        assert_eq!(budget.limits.rss_private_max_mb, 280.0);
    }

    #[test]
    fn env_overrides_apply_to_general_and_limits() {
        let mut budget = Budget::default();
        budget
            .apply_env_overrides(|key| match key {
                "BOSK_PERF_COLD_RUNS" => Some("2".to_string()),
                "BOSK_PERF_LIMIT_GRAPH_FIRST_PAINT_MS" => Some("420".to_string()),
                _ => None,
            })
            .unwrap();
        assert_eq!(budget.general.cold_runs, 2);
        assert_eq!(budget.limits.graph_first_paint_ms, 420.0);
    }

    #[test]
    fn relax_scales_max_up_and_min_down() {
        let max = LimitSpec {
            value: 300.0,
            direction: Direction::Max,
        };
        let min = LimitSpec {
            value: 110.0,
            direction: Direction::Min,
        };
        assert!((max.relaxed(1.5).value - 450.0).abs() < 1e-9);
        assert!((min.relaxed(1.5).value - 110.0 / 1.5).abs() < 1e-9);
    }

    #[test]
    fn platform_cold_start_keys_are_distinct() {
        assert_eq!(
            Platform::Windows.cold_start_limit_key(),
            "cold_start_ms_windows"
        );
        assert_eq!(
            Platform::Macos.cold_start_limit_key(),
            "cold_start_ms_macos"
        );
        assert_eq!(
            Platform::Linux.cold_start_limit_key(),
            "cold_start_ms_linux"
        );
    }

    #[test]
    fn render_budget_roundtrips_through_overlay() {
        let mut budget = Budget::embedded().unwrap();
        budget.set_any("cold_runs", "5").unwrap();
        let rendered = render_budget(&budget);
        let mut parsed = Budget::default();
        parsed.overlay_toml(&rendered).unwrap();
        assert_eq!(parsed.general.cold_runs, 5);
        assert_eq!(parsed.limits, budget.limits);
    }
}
