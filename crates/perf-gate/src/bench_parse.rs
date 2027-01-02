//! 解析各内置实测模式的 stdout 行（`BENCH` / `DIFFBENCH` / `STATUSBENCH`）。
//!
//! 输出格式来自仓库现有 bench 实现（不修改它们）：
//! - `ui-workbench --bench` / `ui-graph --bench`：`BENCH key=value ...`
//! - `ui-workbench --diff-bench`：`DIFFBENCH key=value ...`（`report begin` / `done` 边界）
//! - `ui-workbench --status-bench`：`STATUSBENCH key=value ...`
//!
//! 一行可含多个 `key=value`（如 `BENCH scroll_frames=45 distance_px=10800`），
//! 同一 key 可出现多次（如多次 `BENCH jump_row=N latency_ms=X`），按出现顺序保留。

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchOutput {
    /// 数值型 key -> 按出现顺序的全部值。
    pub numbers: BTreeMap<String, Vec<f64>>,
    /// 非数值/布尔/文本型 key -> 按出现顺序的全部值。
    pub texts: BTreeMap<String, Vec<String>>,
    /// 是否观察到独立的 `<prefix> done` 行。
    pub done: bool,
    /// 匹配该前缀且包含至少一个 key=value 的行数。
    pub data_lines: usize,
}

impl BenchOutput {
    /// 解析指定前缀（`BENCH`、`DIFFBENCH`、`STATUSBENCH`）的所有行。
    pub fn parse(stdout: &str, prefix: &str) -> Self {
        let mut out = Self::default();
        for line in stdout.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix(prefix) else {
                continue;
            };
            // 防止 BENCH 前缀误匹配 BENCHMARK 之类：前缀后必须结束或为空白。
            if !rest.is_empty() && !rest.chars().next().is_some_and(|c| c.is_whitespace()) {
                continue;
            }
            let rest = rest.trim();
            if rest == "done" {
                out.done = true;
                continue;
            }
            if rest.is_empty() || rest == "report begin" {
                continue;
            }
            let mut matched = false;
            for token in rest.split_whitespace() {
                let Some((key, value)) = token.split_once('=') else {
                    continue;
                };
                if key.is_empty() || value.is_empty() {
                    continue;
                }
                matched = true;
                if let Ok(num) = value.parse::<f64>()
                    && num.is_finite()
                {
                    out.numbers.entry(key.to_string()).or_default().push(num);
                } else {
                    out.texts
                        .entry(key.to_string())
                        .or_default()
                        .push(value.to_string());
                }
            }
            if matched {
                out.data_lines += 1;
            }
        }
        out
    }

    /// 某数值指标首次出现的值。
    pub fn first(&self, key: &str) -> Option<f64> {
        self.numbers.get(key).and_then(|v| v.first()).copied()
    }

    /// 某数值指标最后一次出现的值。
    pub fn last(&self, key: &str) -> Option<f64> {
        self.numbers.get(key).and_then(|v| v.last()).copied()
    }

    /// 某数值指标全部取值（多次运行/多行出现，如 jump latency_ms）。
    pub fn all(&self, key: &str) -> &[f64] {
        self.numbers.get(key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// 某文本/布尔指标首次出现的值。
    pub fn text(&self, key: &str) -> Option<&str> {
        self.texts
            .get(key)
            .and_then(|v| v.first())
            .map(String::as_str)
    }

    /// 展平为 JSON 友好的首值 map（数值）。
    pub fn flat_numbers(&self) -> BTreeMap<String, f64> {
        self.numbers
            .iter()
            .filter_map(|(k, v)| v.first().map(|first| (k.clone(), *first)))
            .collect()
    }

    /// 展平为 JSON 友好的首值 map（文本）。
    pub fn flat_texts(&self) -> BTreeMap<String, String> {
        self.texts
            .iter()
            .filter_map(|(k, v)| v.first().map(|first| (k.clone(), first.clone())))
            .collect()
    }
}

/// 解析 `ui-graph --verify` 的 `VERIFY ...` 摘要行。
#[derive(Debug, Clone, PartialEq)]
pub struct VerifySummary {
    pub raw: String,
    pub all_ok: bool,
    pub checks: BTreeMap<String, bool>,
}

/// 从 stdout 中提取最后一条 `VERIFY ` 摘要并判定 `*_ok=true` 是否全绿。
pub fn parse_verify(stdout: &str) -> Option<VerifySummary> {
    let line = stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("VERIFY "))?;
    let raw = line.trim_start_matches("VERIFY ").trim().to_string();
    let mut checks = BTreeMap::new();
    let mut err_ok = true;
    for token in raw.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        if key.ends_with("_ok") {
            let ok = value == "true";
            checks.insert(key.to_string(), ok);
        } else if key == "err" {
            // 摘要格式 err=None 表示无错误；err=Some(...) 视为失败。
            err_ok = value == "None";
        }
    }
    let all_ok = !checks.is_empty() && checks.values().all(|v| *v) && err_ok;
    Some(VerifySummary {
        raw,
        all_ok,
        checks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取自 ui-workbench/src/commit_graph.rs print_report 的真实输出格式。
    const BENCH_SAMPLE: &str = "\
ui-workbench: repos=[\"C:\\\\bench\\\\repo-1m\"] state_dir=x bench=true diff_bench=false sidebar_bench=false status_bench=false conflict_demo=false bench_count=100000
JUMP dispatch row=50000
BENCH window_max_count=100000
BENCH first_batch_ms=42.5
BENCH first_paint_ms=88.4
BENCH load_ms=310.2
BENCH loaded_rows=100000
BENCH scroll_frames=45 distance_px=10800
BENCH scroll_frame_p50_ms=7.10
BENCH scroll_frame_p99_ms=14.80
BENCH scroll_fps_median_est=140.8
BENCH scroll_fps_110_ok=true
BENCH jump_row=50000 latency_ms=12.30
BENCH jump_row=99997 latency_ms=15.60
BENCH done
";

    #[test]
    fn parses_workbench_bench_output() {
        let out = BenchOutput::parse(BENCH_SAMPLE, "BENCH");
        assert!(out.done);
        assert_eq!(out.first("window_max_count"), Some(100000.0));
        assert_eq!(out.first("first_batch_ms"), Some(42.5));
        assert_eq!(out.first("first_paint_ms"), Some(88.4));
        assert_eq!(out.first("load_ms"), Some(310.2));
        assert_eq!(out.first("loaded_rows"), Some(100000.0));
        assert_eq!(out.first("scroll_frames"), Some(45.0));
        assert_eq!(out.first("distance_px"), Some(10800.0));
        assert_eq!(out.first("scroll_frame_p50_ms"), Some(7.1));
        assert_eq!(out.first("scroll_frame_p99_ms"), Some(14.8));
        assert_eq!(out.first("scroll_fps_median_est"), Some(140.8));
        assert_eq!(out.text("scroll_fps_110_ok"), Some("true"));
        assert_eq!(out.all("jump_row"), &[50000.0, 99997.0]);
        assert_eq!(out.all("latency_ms"), &[12.3, 15.6]);
        assert!(out.data_lines >= 10);
    }

    /// 取自 ui-workbench/src/diff_view.rs print_report 的真实输出格式。
    const DIFF_SAMPLE: &str = "\
DIFFBENCH fixture ready repo=C:\\\\tmp\\\\x small=abc large=def large_added=50000
DIFFBENCH fixture built in 0.6s
DIFFBENCH select small abc
DIFFBENCH small_applied_ms=12.30
DIFFBENCH cached_applied_ms=1.20
DIFFBENCH large_applied_ms=95.10
DIFFBENCH small_first_frame_ms=18.20
DIFFBENCH cached_first_frame_ms=2.10
DIFFBENCH large_skeleton_first_frame_ms=44.50
DIFFBENCH report begin
DIFFBENCH small_select_to_applied_ms=14.20
DIFFBENCH small_select_to_first_frame_ms=21.50
DIFFBENCH cached_select_to_applied_ms=1.80
DIFFBENCH cached_select_to_first_frame_ms=3.40
DIFFBENCH large_skeleton_first_frame_ms=52.60
DIFFBENCH large_select_to_applied_ms=180.70
DIFFBENCH large_load_ms=90.10 parse_ms=14.30
DIFFBENCH scroll_frames=12
DIFFBENCH scroll_frame_p50_ms=6.80
DIFFBENCH scroll_frame_p99_ms=15.90
DIFFBENCH scroll_fps_median_est=147.1
DIFFBENCH scroll_events=12
DIFFBENCH done
";

    #[test]
    fn parses_diff_bench_report_lines_not_progress_lines() {
        let out = BenchOutput::parse(DIFF_SAMPLE, "DIFFBENCH");
        assert!(out.done);
        // report 段之前也有 large_skeleton_first_frame_ms=44.50，first() 取第一处出现；
        // 报告值应取最后出现的 report 行（last），或单次报告解析时用 last。
        assert_eq!(out.last("large_skeleton_first_frame_ms"), Some(52.6));
        assert_eq!(out.first("small_select_to_applied_ms"), Some(14.2));
        assert_eq!(out.first("small_select_to_first_frame_ms"), Some(21.5));
        assert_eq!(out.first("cached_select_to_applied_ms"), Some(1.8));
        assert_eq!(out.first("cached_select_to_first_frame_ms"), Some(3.4));
        assert_eq!(out.first("large_select_to_applied_ms"), Some(180.7));
        assert_eq!(out.first("large_load_ms"), Some(90.1));
        assert_eq!(out.first("parse_ms"), Some(14.3));
        assert_eq!(out.first("scroll_frame_p50_ms"), Some(6.8));
        assert_eq!(out.first("scroll_frame_p99_ms"), Some(15.9));
        assert_eq!(out.first("scroll_fps_median_est"), Some(147.1));
        assert_eq!(out.first("scroll_events"), Some(12.0));
    }

    /// 取自 ui-workbench/src/status_view.rs print_report 的真实输出格式。
    const STATUS_SAMPLE: &str = "\
STATUSBENCH fixture line ignored
STATUSBENCH entries=7500
STATUSBENCH staged=10
STATUSBENCH unstaged=7480
STATUSBENCH untracked=10
STATUSBENCH unmerged=0
STATUSBENCH rows=7500
STATUSBENCH load_ms=412.5
STATUSBENCH scan_ms=388.0
STATUSBENCH scroll_frames=30 distance_px=6500
STATUSBENCH scroll_frame_p50_ms=7.20
STATUSBENCH scroll_frame_p99_ms=15.10
STATUSBENCH scroll_fps_median_est=138.9
STATUSBENCH done
";

    #[test]
    fn parses_status_bench_output() {
        let out = BenchOutput::parse(STATUS_SAMPLE, "STATUSBENCH");
        assert!(out.done);
        assert_eq!(out.first("entries"), Some(7500.0));
        assert_eq!(out.first("staged"), Some(10.0));
        assert_eq!(out.first("unstaged"), Some(7480.0));
        assert_eq!(out.first("load_ms"), Some(412.5));
        assert_eq!(out.first("scan_ms"), Some(388.0));
        assert_eq!(out.first("scroll_frames"), Some(30.0));
        assert_eq!(out.first("distance_px"), Some(6500.0));
        assert_eq!(out.first("scroll_frame_p99_ms"), Some(15.1));
        assert_eq!(out.first("scroll_fps_median_est"), Some(138.9));
    }

    #[test]
    fn requires_done_marker_and_prefix_boundary() {
        let out = BenchOutput::parse("BENCH first_paint_ms=12.0\n", "BENCH");
        assert!(!out.done);
        assert_eq!(out.first("first_paint_ms"), Some(12.0));

        let out = BenchOutput::parse("BENCHMARK first_paint_ms=12.0\n", "BENCH");
        assert!(out.numbers.is_empty());
        assert_eq!(out.data_lines, 0);
        assert!(!out.done);
    }

    #[test]
    fn parses_verify_summary() {
        let stdout = "\
LOADED rows=100000 max_lanes=8 lane_reuse=12 graph=present(commits=1000000,gen=1)
VERIFY verify: engine=100000 git=100000 count_ok=true first_ok=true set_ok=true date_order_ok=true children_first_ok=true err=None
BENCH done
";
        let verify = parse_verify(stdout).expect("verify line");
        assert!(verify.all_ok);
        assert_eq!(verify.checks.len(), 5);
        assert_eq!(verify.checks.get("count_ok"), Some(&true));

        let bad = "VERIFY verify: engine=10 git=9 count_ok=false first_ok=true set_ok=false date_order_ok=true children_first_ok=true err=None\n";
        let verify = parse_verify(bad).expect("verify line");
        assert!(!verify.all_ok);
        assert_eq!(verify.checks.get("count_ok"), Some(&false));

        let err = "VERIFY verify: count_ok=true err=Some(\"git failed\")\n";
        let verify = parse_verify(err).expect("verify line");
        assert!(!verify.all_ok);
        assert!(parse_verify("LOADED rows=1\n").is_none());
    }

    #[test]
    fn flat_maps_keep_first_values() {
        let out = BenchOutput::parse(BENCH_SAMPLE, "BENCH");
        let nums = out.flat_numbers();
        assert_eq!(nums.get("first_paint_ms"), Some(&88.4));
        assert_eq!(nums.get("jump_row"), Some(&50000.0));
        let texts = out.flat_texts();
        assert_eq!(
            texts.get("scroll_fps_110_ok").map(String::as_str),
            Some("true")
        );
    }
}
