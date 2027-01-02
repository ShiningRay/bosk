//! 对照表生成与评估：Sample -> Row -> Markdown / JSON 报告。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{Budget, Direction, LimitSpec, Platform};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Warn,
    Skip,
    Info,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Warn => "warn",
            Self::Skip => "skip",
            Self::Info => "info",
        }
    }

    pub fn zh(self) -> &'static str {
        match self {
            Self::Pass => "达标",
            Self::Fail => "未达标",
            Self::Warn => "警告",
            Self::Skip => "跳过",
            Self::Info => "信息",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SampleValue {
    /// 实测值。
    Value(f64),
    /// 本次应采集但缺失/运行失败（判定为未达标；warn-only 下为警告）。
    Missing(String),
    /// 未运行（夹具/二进制缺失、未启用等），不参与达标判定。
    Skipped(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub value: SampleValue,
    /// 指向 Budget::limits 的键；None 表示信息项（不判定）。
    pub limit_key: Option<String>,
    /// 内联阈值（如 bench 成功次数 >= 期望次数）；不随 --relax 放宽。
    pub inline_limit: Option<LimitSpec>,
    pub source: String,
    pub detail: String,
    pub target_note: Option<String>,
}

impl Sample {
    pub fn new(
        key: &str,
        label: &str,
        unit: &str,
        value: SampleValue,
        limit_key: Option<&str>,
        source: &str,
        detail: &str,
    ) -> Self {
        Self {
            key: key.to_string(),
            label: label.to_string(),
            unit: unit.to_string(),
            value,
            limit_key: limit_key.map(str::to_string),
            inline_limit: None,
            source: source.to_string(),
            detail: detail.to_string(),
            target_note: None,
        }
    }

    pub fn measured(
        key: &str,
        label: &str,
        unit: &str,
        value: f64,
        limit_key: &str,
        source: &str,
        detail: &str,
    ) -> Self {
        Self::new(
            key,
            label,
            unit,
            SampleValue::Value(value),
            Some(limit_key),
            source,
            detail,
        )
    }

    pub fn info(
        key: &str,
        label: &str,
        unit: &str,
        value: f64,
        source: &str,
        detail: &str,
    ) -> Self {
        Self::new(
            key,
            label,
            unit,
            SampleValue::Value(value),
            None,
            source,
            detail,
        )
    }

    pub fn missing(
        key: &str,
        label: &str,
        unit: &str,
        limit_key: &str,
        source: &str,
        reason: &str,
    ) -> Self {
        Self::new(
            key,
            label,
            unit,
            SampleValue::Missing(reason.to_string()),
            Some(limit_key),
            source,
            reason,
        )
    }

    pub fn skipped(
        key: &str,
        label: &str,
        unit: &str,
        limit_key: &str,
        source: &str,
        reason: &str,
    ) -> Self {
        Self::new(
            key,
            label,
            unit,
            SampleValue::Skipped(reason.to_string()),
            Some(limit_key),
            source,
            reason,
        )
    }

    pub fn with_target_note(mut self, note: &str) -> Self {
        self.target_note = Some(note.to_string());
        self
    }

    pub fn with_inline_limit(mut self, limit: LimitSpec) -> Self {
        self.inline_limit = Some(limit);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub warn_only: bool,
    pub relax: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            warn_only: false,
            relax: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub status: Status,
    pub actual: Option<f64>,
    pub configured_limit: Option<f64>,
    pub limit: Option<f64>,
    pub direction: Option<Direction>,
    pub target: String,
    pub actual_display: String,
    pub source: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct FixtureSummary {
    pub dir: String,
    pub repo_path: String,
    pub repo_exists: bool,
    pub dirty_path: String,
    pub dirty_exists: bool,
    pub small_mode: bool,
    pub small_repo_commits: Option<usize>,
    pub small_dirty_files: Option<usize>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunRecord {
    pub suite: String,
    pub mode: String,
    pub argv: Vec<String>,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub timed_out: bool,
    pub killed_after_done: bool,
    pub duration_ms: f64,
    pub peak_rss_mb: Option<f64>,
    /// 峰值私有内存（Windows 内核 PeakPrivateUsage 与采样 PrivateUsage 的最大值；Linux 采样 RssAnon 峰值）。
    pub peak_private_mb: Option<f64>,
    /// bench 结束/报告后低频工作集构成快照（MiB）；None 表示未采集。
    pub end_private_resident_mb: Option<f64>,
    pub end_file_mapped_resident_mb: Option<f64>,
    pub end_image_resident_mb: Option<f64>,
    pub done_marker: bool,
    pub error: Option<String>,
    pub metrics: BTreeMap<String, f64>,
    pub flags: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub generated_at_utc: String,
    pub platform: Platform,
    pub arch: String,
    pub fixtures: FixtureSummary,
    pub policy: Policy,
    pub rows: Vec<Row>,
    pub runs: Vec<RunRecord>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn count(&self, status: Status) -> usize {
        self.rows.iter().filter(|row| row.status == status).count()
    }

    pub fn exit_code(&self) -> i32 {
        if self.count(Status::Fail) > 0 { 1 } else { 0 }
    }

    pub fn overall_status(&self) -> &'static str {
        if self.count(Status::Fail) > 0 {
            "fail"
        } else if self.count(Status::Warn) > 0 {
            "warn"
        } else if self.count(Status::Pass) + self.count(Status::Info) == 0 {
            "skipped"
        } else {
            "pass"
        }
    }
}

/// 评估所有采样项，生成对照表行。`warn_only` 时未达标转为警告（不阻断退出码）。
pub fn evaluate(samples: Vec<Sample>, budget: &Budget, policy: &Policy) -> Vec<Row> {
    samples
        .into_iter()
        .map(|sample| evaluate_one(sample, budget, policy))
        .collect()
}

fn evaluate_one(sample: Sample, budget: &Budget, policy: &Policy) -> Row {
    let (configured_limit, effective_limit) = match sample.inline_limit {
        Some(spec) => (Some(spec), Some(spec)),
        None => match sample
            .limit_key
            .as_deref()
            .and_then(|key| budget.limits.get(key))
        {
            Some(spec) => (Some(spec), Some(spec.relaxed(policy.relax))),
            None => (None, None),
        },
    };

    let mut target = match effective_limit {
        Some(spec) => {
            let base = format!(
                "{} {}",
                spec.direction.symbol(),
                format_quantity(spec.value, &sample.unit)
            );
            let mut text = base;
            if let Some(note) = &sample.target_note {
                let _ = write!(text, "（{note}）");
            }
            if let Some(configured) = configured_limit
                && (policy.relax - 1.0).abs() > f64::EPSILON
                && sample.inline_limit.is_none()
            {
                let _ = write!(
                    text,
                    "（放宽 ×{}，基准 {}）",
                    format_factor(policy.relax),
                    format_quantity(configured.value, &sample.unit)
                );
            }
            text
        }
        None => "参考（无硬阈值）".to_string(),
    };
    if target.is_empty() {
        target = "—".to_string();
    }

    let (status, actual, actual_display) = match sample.value {
        SampleValue::Value(v) => {
            let status = match effective_limit {
                Some(spec) => {
                    if spec.direction.passes(v, spec.value) {
                        Status::Pass
                    } else if policy.warn_only {
                        Status::Warn
                    } else {
                        Status::Fail
                    }
                }
                None => Status::Info,
            };
            (status, Some(v), format_quantity(v, &sample.unit))
        }
        SampleValue::Missing(reason) => {
            let status = if policy.warn_only {
                Status::Warn
            } else {
                Status::Fail
            };
            let detail = if reason.is_empty() {
                "未采集到该指标".to_string()
            } else {
                reason
            };
            (status, None, format!("未采集：{detail}"))
        }
        SampleValue::Skipped(reason) => {
            let detail = if reason.is_empty() {
                "跳过".to_string()
            } else {
                reason
            };
            (Status::Skip, None, format!("跳过：{detail}"))
        }
    };

    Row {
        key: sample.key,
        label: sample.label,
        unit: sample.unit,
        status,
        actual,
        configured_limit: configured_limit.map(|l| l.value),
        limit: effective_limit.map(|l| l.value),
        direction: effective_limit.map(|l| l.direction),
        target,
        actual_display,
        source: sample.source,
        detail: sample.detail,
    }
}

fn format_factor(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

/// 按单位格式化实测/阈值，保证对照表可读。
pub fn format_quantity(value: f64, unit: &str) -> String {
    match unit {
        "ms" => {
            if value.abs() >= 100.0 {
                format!("{value:.1} ms")
            } else {
                format!("{value:.2} ms")
            }
        }
        "fps" => format!("{value:.1} fps"),
        "MB" => format!("{value:.1} MB"),
        "runs" => format!("{value:.0} 次"),
        "count" => format!("{value:.0}"),
        "s" => format!("{value:.1} s"),
        other => {
            if (value - value.round()).abs() < 1e-9 {
                format!("{value:.0} {other}")
            } else {
                format!("{value:.2} {other}")
            }
        }
    }
}

pub fn now_utc_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_utc(secs)
}

/// Unix 秒 -> `YYYY-MM-DDTHH:MM:SSZ`（Howard Hinnant civil_from_days）。
pub fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn escape_md_cell(text: &str) -> String {
    text.replace(['\r', '\n'], " ").replace('|', "\\|")
}

pub fn policy_summary(policy: &Policy) -> String {
    let mode = if policy.warn_only {
        "warn-only（未达标仅告警，退出码保持 0）"
    } else {
        "强制执行（存在未达标项时退出码 = 1）"
    };
    if (policy.relax - 1.0).abs() > f64::EPSILON {
        format!("{mode}；阈值放宽 ×{}", format_factor(policy.relax))
    } else {
        mode.to_string()
    }
}

pub fn overall_zh(report: &Report) -> &'static str {
    match report.overall_status() {
        "fail" => "未通过（FAIL）",
        "warn" => "通过（有警告，warn-only）",
        "skipped" => "通过（无有效指标，全部跳过）",
        _ => "通过（PASS）",
    }
}

pub fn report_to_markdown(report: &Report) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# Bosk 性能门禁报告（docs/plan.md §6.4）\n");
    let _ = writeln!(s, "- 生成时间（UTC）：{}", report.generated_at_utc);
    let _ = writeln!(s, "- 平台：{} / {}", report.platform.as_str(), report.arch);
    let _ = writeln!(
        s,
        "- 夹具：`{}`（repo：`{}`，存在={}；dirty：`{}`，存在={}；小型合成={}）",
        report.fixtures.dir,
        report.fixtures.repo_path,
        report.fixtures.repo_exists,
        report.fixtures.dirty_path,
        report.fixtures.dirty_exists,
        report.fixtures.small_mode
    );
    let _ = writeln!(s, "- 策略：{}", policy_summary(&report.policy));
    let _ = writeln!(
        s,
        "- 汇总：{} · 达标 {} · 未达标 {} · 警告 {} · 跳过 {} · 信息 {}",
        overall_zh(report),
        report.count(Status::Pass),
        report.count(Status::Fail),
        report.count(Status::Warn),
        report.count(Status::Skip),
        report.count(Status::Info),
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "| 指标 | 目标 | 实测 | 结果 | 来源 | 备注 |");
    let _ = writeln!(s, "| --- | --- | --- | --- | --- | --- |");
    for row in &report.rows {
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} |",
            escape_md_cell(&row.label),
            escape_md_cell(&row.target),
            escape_md_cell(&row.actual_display),
            row.status.zh(),
            escape_md_cell(&row.source),
            escape_md_cell(&row.detail),
        );
    }
    if !report.notes.is_empty() {
        let _ = writeln!(s, "\n## 说明\n");
        for note in &report.notes {
            let _ = writeln!(s, "- {note}");
        }
    }
    if !report.runs.is_empty() {
        let _ = writeln!(s, "\n## 运行记录\n");
        for run in &report.runs {
            let argv = if run.argv.is_empty() {
                "（进程内）".to_string()
            } else {
                run.argv
                    .iter()
                    .map(|a| shell_quote(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let rss = run
                .peak_rss_mb
                .map(|mb| format!("{mb:.1} MB"))
                .unwrap_or_else(|| "—".to_string());
            let _ = writeln!(
                s,
                "- `{}` / {}：{}；exit={:?}；耗时 {:.0} ms；峰值 RSS {}；done={}{}；argv=`{}`",
                run.suite,
                run.mode,
                if run.success { "成功" } else { "失败" },
                run.exit_code,
                run.duration_ms,
                rss,
                run.done_marker,
                if run.killed_after_done {
                    "；由 runner 在 done/采样结束后终止"
                } else {
                    ""
                },
                argv,
            );
            if let Some(err) = &run.error {
                let _ = writeln!(s, "  - 错误：{}", escape_md_cell(err));
            }
            let private_rss = run
                .peak_private_mb
                .map(|mb| format!("{mb:.1} MB"))
                .unwrap_or_else(|| "—".to_string());
            if run.peak_private_mb.is_some()
                || run.end_file_mapped_resident_mb.is_some()
                || run.end_private_resident_mb.is_some()
            {
                let fmt_mb = |v: Option<f64>| {
                    v.map(|mb| format!("{mb:.1} MB"))
                        .unwrap_or_else(|| "—".to_string())
                };
                let _ = writeln!(
                    s,
                    "  - 内存口径：峰值私有内存 {}；结束快照构成：私有常驻 {} / 文件映射常驻(MEM_MAPPED，含 pack/idx 页缓存) {} / 镜像常驻 {}",
                    private_rss,
                    fmt_mb(run.end_private_resident_mb),
                    fmt_mb(run.end_file_mapped_resident_mb),
                    fmt_mb(run.end_image_resident_mb),
                );
            }
        }
    }
    s
}

fn shell_quote(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\'')
    {
        format!("{arg:?}")
    } else {
        arg.to_string()
    }
}

fn json_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_num(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_string()
    }
}

fn json_opt_num(value: Option<f64>) -> String {
    value.map(json_num).unwrap_or_else(|| "null".to_string())
}

fn row_to_json(row: &Row) -> String {
    let direction = row
        .direction
        .map(|d| match d {
            Direction::Max => "\"max\"",
            Direction::Min => "\"min\"",
        })
        .unwrap_or("null");
    format!(
        "    {{\n      \"key\": {},\n      \"label\": {},\n      \"unit\": {},\n      \"status\": {},\n      \"actual\": {},\n      \"configured_limit\": {},\n      \"limit\": {},\n      \"direction\": {},\n      \"target\": {},\n      \"actual_display\": {},\n      \"source\": {},\n      \"detail\": {}\n    }}",
        json_str(&row.key),
        json_str(&row.label),
        json_str(&row.unit),
        json_str(row.status.as_str()),
        json_opt_num(row.actual),
        json_opt_num(row.configured_limit),
        json_opt_num(row.limit),
        direction,
        json_str(&row.target),
        json_str(&row.actual_display),
        json_str(&row.source),
        json_str(&row.detail),
    )
}

fn map_to_json(map: &BTreeMap<String, f64>) -> String {
    let items: Vec<String> = map
        .iter()
        .map(|(k, v)| format!("{}: {}", json_str(k), json_num(*v)))
        .collect();
    format!("{{{}}}", items.join(", "))
}

fn text_map_to_json(map: &BTreeMap<String, String>) -> String {
    let items: Vec<String> = map
        .iter()
        .map(|(k, v)| format!("{}: {}", json_str(k), json_str(v)))
        .collect();
    format!("{{{}}}", items.join(", "))
}

fn run_to_json(run: &RunRecord) -> String {
    let argv: Vec<String> = run.argv.iter().map(|a| json_str(a)).collect();
    format!(
        "    {{\n      \"suite\": {},\n      \"mode\": {},\n      \"argv\": [{}],\n      \"exit_code\": {},\n      \"success\": {},\n      \"timed_out\": {},\n      \"killed_after_done\": {},\n      \"duration_ms\": {},\n      \"peak_rss_mb\": {},\n      \"peak_private_mb\": {},\n      \"end_private_resident_mb\": {},\n      \"end_file_mapped_resident_mb\": {},\n      \"end_image_resident_mb\": {},\n      \"done_marker\": {},\n      \"error\": {},\n      \"metrics\": {},\n      \"flags\": {}\n    }}",
        json_str(&run.suite),
        json_str(&run.mode),
        argv.join(", "),
        run.exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "null".to_string()),
        run.success,
        run.timed_out,
        run.killed_after_done,
        json_num(run.duration_ms),
        json_opt_num(run.peak_rss_mb),
        json_opt_num(run.peak_private_mb),
        json_opt_num(run.end_private_resident_mb),
        json_opt_num(run.end_file_mapped_resident_mb),
        json_opt_num(run.end_image_resident_mb),
        run.done_marker,
        run.error
            .as_ref()
            .map(|e| json_str(e))
            .unwrap_or_else(|| "null".to_string()),
        map_to_json(&run.metrics),
        text_map_to_json(&run.flags),
    )
}

pub fn report_to_json(report: &Report) -> String {
    let rows = report
        .rows
        .iter()
        .map(row_to_json)
        .collect::<Vec<_>>()
        .join(",\n");
    let runs = report
        .runs
        .iter()
        .map(run_to_json)
        .collect::<Vec<_>>()
        .join(",\n");
    let notes = report
        .notes
        .iter()
        .map(|n| format!("    {}", json_str(n)))
        .collect::<Vec<_>>()
        .join(",\n");
    let fixture_notes = report
        .fixtures
        .notes
        .iter()
        .map(|n| json_str(n))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{{\n  \"schema_version\": 1,\n  \"generated_at_utc\": {},\n  \"platform\": {},\n  \"arch\": {},\n  \"policy\": {{\n    \"warn_only\": {},\n    \"relax\": {},\n    \"exit_code\": {}\n  }},\n  \"summary\": {{\n    \"status\": {},\n    \"overall\": {},\n    \"passed\": {},\n    \"failed\": {},\n    \"warned\": {},\n    \"skipped\": {},\n    \"info\": {}\n  }},\n  \"fixtures\": {{\n    \"dir\": {},\n    \"repo_path\": {},\n    \"repo_exists\": {},\n    \"dirty_path\": {},\n    \"dirty_exists\": {},\n    \"small_mode\": {},\n    \"small_repo_commits\": {},\n    \"small_dirty_files\": {},\n    \"notes\": [{}]\n  }},\n  \"rows\": [\n{}\n  ],\n  \"runs\": [\n{}\n  ],\n  \"notes\": [\n{}\n  ]\n}}\n",
        json_str(&report.generated_at_utc),
        json_str(report.platform.as_str()),
        json_str(&report.arch),
        report.policy.warn_only,
        json_num(report.policy.relax),
        report.exit_code(),
        json_str(report.overall_status()),
        json_str(overall_zh(report)),
        report.count(Status::Pass),
        report.count(Status::Fail),
        report.count(Status::Warn),
        report.count(Status::Skip),
        report.count(Status::Info),
        json_str(&report.fixtures.dir),
        json_str(&report.fixtures.repo_path),
        report.fixtures.repo_exists,
        json_str(&report.fixtures.dirty_path),
        report.fixtures.dirty_exists,
        report.fixtures.small_mode,
        report
            .fixtures
            .small_repo_commits
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        report
            .fixtures
            .small_dirty_files
            .map(|v| v.to_string())
            .unwrap_or_else(|| "null".to_string()),
        fixture_notes,
        rows,
        runs,
        notes,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_max_and_min_directions() {
        let budget = Budget::default();
        let policy = Policy::default();
        let samples = vec![
            Sample::measured(
                "graph_first_paint_ms",
                "首屏",
                "ms",
                299.0,
                "graph_first_paint_ms",
                "b",
                "d",
            ),
            Sample::measured(
                "scroll_p99_ms",
                "p99",
                "ms",
                16.1,
                "scroll_p99_ms",
                "b",
                "d",
            ),
            Sample::measured(
                "scroll_fps_min",
                "fps",
                "fps",
                109.0,
                "scroll_fps_min",
                "b",
                "d",
            ),
            Sample::measured(
                "commit_switch_ms",
                "切换",
                "ms",
                80.0,
                "commit_switch_ms",
                "b",
                "d",
            ),
        ];
        let rows = evaluate(samples, &budget, &policy);
        assert_eq!(rows[0].status, Status::Pass);
        assert_eq!(rows[1].status, Status::Fail);
        assert_eq!(rows[2].status, Status::Fail);
        // 边界等于阈值算达标（≤ / ≥）。
        assert_eq!(rows[3].status, Status::Pass);
        assert_eq!(rows[0].target, "≤ 300.0 ms");
        assert_eq!(rows[2].target, "≥ 110.0 fps");
    }

    #[test]
    fn warn_only_turns_failures_into_warnings_and_keeps_exit_zero() {
        let budget = Budget::default();
        let samples = vec![Sample::measured(
            "scroll_p99_ms",
            "p99",
            "ms",
            25.0,
            "scroll_p99_ms",
            "b",
            "d",
        )];
        let strict = evaluate(samples.clone(), &budget, &Policy::default());
        assert_eq!(strict[0].status, Status::Fail);
        let strict_report = Report {
            generated_at_utc: "2027-01-02T00:00:00Z".into(),
            platform: Platform::Windows,
            arch: "x86_64".into(),
            fixtures: fixture_summary(),
            policy: Policy::default(),
            rows: strict,
            runs: vec![],
            notes: vec![],
        };
        assert_eq!(strict_report.exit_code(), 1);
        assert_eq!(strict_report.overall_status(), "fail");

        let policy = Policy {
            warn_only: true,
            relax: 1.0,
        };
        let rows = evaluate(samples, &budget, &policy);
        assert_eq!(rows[0].status, Status::Warn);
        let report = Report {
            policy,
            rows,
            ..strict_report
        };
        assert_eq!(report.exit_code(), 0);
        assert_eq!(report.overall_status(), "warn");
    }

    #[test]
    fn relax_scales_thresholds_and_reports_base() {
        let budget = Budget::default();
        let policy = Policy {
            warn_only: false,
            relax: 1.5,
        };
        let samples = vec![
            Sample::measured(
                "graph_first_paint_ms",
                "首屏",
                "ms",
                400.0,
                "graph_first_paint_ms",
                "b",
                "d",
            ),
            Sample::measured(
                "scroll_fps_min",
                "fps",
                "fps",
                80.0,
                "scroll_fps_min",
                "b",
                "d",
            ),
        ];
        let rows = evaluate(samples, &budget, &policy);
        assert_eq!(rows[0].status, Status::Pass);
        assert_eq!(rows[0].limit, Some(450.0));
        assert_eq!(rows[0].configured_limit, Some(300.0));
        assert!(rows[0].target.contains("放宽 ×1.5"));
        assert!(rows[0].target.contains("基准 300.0 ms"));
        assert_eq!(rows[1].status, Status::Pass);
        assert!((rows[1].limit.unwrap() - 110.0 / 1.5).abs() < 1e-9);
    }

    #[test]
    fn missing_fails_or_warns_while_skipped_never_fails() {
        let budget = Budget::default();
        let samples = vec![
            Sample::missing(
                "graph_first_paint_ms",
                "首屏",
                "ms",
                "graph_first_paint_ms",
                "b",
                "崩溃",
            ),
            Sample::skipped(
                "commit_switch_ms",
                "切换",
                "ms",
                "commit_switch_ms",
                "b",
                "无二进制",
            ),
        ];
        let rows = evaluate(samples.clone(), &budget, &Policy::default());
        assert_eq!(rows[0].status, Status::Fail);
        assert_eq!(rows[1].status, Status::Skip);
        assert!(rows[1].actual_display.contains("跳过"));

        let warn_policy = Policy {
            warn_only: true,
            relax: 1.0,
        };
        let rows = evaluate(samples, &budget, &warn_policy);
        assert_eq!(rows[0].status, Status::Warn);
        assert_eq!(rows[1].status, Status::Skip);
    }

    #[test]
    fn info_sample_without_limit_is_informational() {
        let budget = Budget::default();
        let rows = evaluate(
            vec![Sample::info("load_ms", "加载", "ms", 500.0, "b", "d")],
            &budget,
            &Policy::default(),
        );
        assert_eq!(rows[0].status, Status::Info);
        assert_eq!(rows[0].target, "参考（无硬阈值）");
    }

    #[test]
    fn inline_limit_is_not_relaxed() {
        let budget = Budget::default();
        let policy = Policy {
            warn_only: false,
            relax: 2.0,
        };
        let rows = evaluate(
            vec![
                Sample::measured("graph_runs", "runs", "runs", 2.0, "", "b", "d")
                    .with_inline_limit(LimitSpec {
                        value: 3.0,
                        direction: Direction::Min,
                    }),
            ],
            &budget,
            &policy,
        );
        assert_eq!(rows[0].status, Status::Fail);
        assert_eq!(rows[0].limit, Some(3.0));
        assert_eq!(rows[0].target, "≥ 3 次");
    }

    fn fixture_summary() -> FixtureSummary {
        FixtureSummary {
            dir: "C:\\fixtures".into(),
            repo_path: "C:\\fixtures\\repo-1m".into(),
            repo_exists: true,
            dirty_path: "C:\\fixtures\\dirty-50k".into(),
            dirty_exists: false,
            small_mode: false,
            small_repo_commits: None,
            small_dirty_files: None,
            notes: vec!["fixture note".into()],
        }
    }

    #[test]
    fn markdown_table_contains_rows_and_escapes_pipes() {
        let budget = Budget::default();
        let samples = vec![
            Sample::measured(
                "graph_first_paint_ms",
                "首屏 | 管道",
                "ms",
                123.4,
                "graph_first_paint_ms",
                "ui-workbench --bench",
                "detail | pipe\nline2",
            ),
            Sample::skipped(
                "commit_switch_ms",
                "切换",
                "ms",
                "commit_switch_ms",
                "b",
                "缺二进制",
            ),
        ];
        let rows = evaluate(samples, &budget, &Policy::default());
        let report = Report {
            generated_at_utc: format_unix_utc(1_700_000_000),
            platform: Platform::Linux,
            arch: "x86_64".into(),
            fixtures: fixture_summary(),
            policy: Policy::default(),
            rows,
            runs: vec![RunRecord {
                suite: "graph".into(),
                mode: "bench".into(),
                argv: vec!["ui-workbench".into(), "--bench".into()],
                exit_code: Some(0),
                success: true,
                done_marker: true,
                duration_ms: 1234.0,
                peak_rss_mb: Some(42.5),
                metrics: BTreeMap::from([("first_paint_ms".to_string(), 123.4)]),
                ..Default::default()
            }],
            notes: vec!["note one".into()],
        };
        let md = report_to_markdown(&report);
        assert!(md.contains("# Bosk 性能门禁报告"));
        assert!(md.contains("2023-11-14T22:13:20Z"));
        assert!(md.contains("| 首屏 \\| 管道 | ≤ 300.0 ms | 123.4 ms | 达标 |"));
        assert!(md.contains("detail \\| pipe line2"));
        assert!(md.contains("跳过"));
        assert!(md.contains("`graph` / bench：成功"));
        assert!(md.contains("- note one"));
        assert!(md.contains("linux / x86_64"));
    }

    #[test]
    fn json_report_escapes_strings_and_numbers() {
        let budget = Budget::default();
        let samples = vec![
            Sample::measured(
                "graph_first_paint_ms",
                "首屏 \"quoted\"",
                "ms",
                123.4,
                "graph_first_paint_ms",
                "b\\c",
                "line1\nline2\ttab",
            ),
            Sample::skipped(
                "commit_switch_ms",
                "切换",
                "ms",
                "commit_switch_ms",
                "b",
                "缺二进制",
            ),
        ];
        let rows = evaluate(samples, &budget, &Policy::default());
        let report = Report {
            generated_at_utc: "2027-01-02T00:00:00Z".into(),
            platform: Platform::Windows,
            arch: "x86_64".into(),
            fixtures: fixture_summary(),
            policy: Policy {
                warn_only: true,
                relax: 1.5,
            },
            rows,
            runs: vec![RunRecord {
                suite: "graph".into(),
                mode: "bench".into(),
                argv: vec![
                    r"C:\Program Files\ui-workbench.exe".into(),
                    "--bench".into(),
                ],
                exit_code: Some(0),
                success: true,
                done_marker: true,
                duration_ms: 999.5,
                peak_rss_mb: Some(50.1),
                metrics: BTreeMap::from([("first_paint_ms".to_string(), 123.4)]),
                flags: BTreeMap::from([("scroll_fps_110_ok".to_string(), "true".to_string())]),
                ..Default::default()
            }],
            notes: vec!["note \"x\"\nline".into()],
        };
        let json = report_to_json(&report);
        assert!(json.contains("\"schema_version\": 1"));
        assert!(json.contains("\"status\": \"warn\"") || json.contains("\"status\": \"pass\""));
        assert!(json.contains("\\\"quoted\\\""));
        assert!(json.contains("b\\\\c"));
        assert!(json.contains("line1\\nline2\\ttab"));
        assert!(json.contains("C:\\\\Program Files\\\\ui-workbench.exe"));
        assert!(json.contains("\"first_paint_ms\": 123.4"));
        assert!(json.contains("\"warn_only\": true"));
        assert!(json.contains("\"exit_code\": 0"));
        // 括号/花括号基本平衡的冒烟检查（真正的 JSON 解析由 CI 工具或人工复核）。
        assert_eq!(json.matches('{').count(), json.matches('}').count());
        assert_eq!(json.matches('[').count(), json.matches(']').count());
    }
}
