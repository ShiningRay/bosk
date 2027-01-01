//! 结果模型：逐仓库×操作结果、汇总、CSV 导出。

use std::path::PathBuf;
use std::time::Duration;

use crate::operation::Operation;
use crate::request::BatchRequest;
use crate::sync::SyncOutcome;

/// 单条批量结果状态（docs/plan.md §10.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStatus {
    /// 操作完成且达成目标（fetch up-to-date/fetched、pull 成功、push 成功等）。
    Success,
    /// 操作失败（git 错误、认证失败、被拒、超时、预检策略 Fail 等）。
    Failed {
        /// 已脱敏的错误摘要。
        error: String,
    },
    /// 预检默认跳过（含 dirty / no_upstream / in_progress 等）跳过。
    Skipped {
        /// 跳过原因（含稳定 code，如 `dirty` / `no_upstream` / `in_progress`）。
        reason: String,
    },
    /// 用户取消（在途进程已终止，待执行项未启动）。
    Cancelled,
}

impl BatchStatus {
    /// CSV / 汇总用稳定标签。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed { .. } => "failed",
            Self::Skipped { .. } => "skipped",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否成功。
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }

    /// 是否失败。
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    /// 错误/跳过摘要（成功为空，取消为 "cancelled"）。
    pub fn summary(&self) -> String {
        match self {
            Self::Success => String::new(),
            Self::Failed { error } => error.clone(),
            Self::Skipped { reason } => reason.clone(),
            Self::Cancelled => "cancelled".to_string(),
        }
    }
}

/// 单仓库 × 单操作的结果（含耗时与可展开日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// 仓库路径。
    pub repo: PathBuf,
    /// 执行的操作。
    pub operation: Operation,
    /// 结果状态。
    pub status: BatchStatus,
    /// 该条结果耗时（预检跳过为预检耗时；执行为任务耗时）。
    pub duration: Duration,
    /// 详细日志（git 输出/进度/执行过的命令；已脱敏 URL userinfo）。
    pub log: String,
    /// Quick Sync 专项结果（`Operation::Sync` 时有值；其他操作为 `None`）。
    pub sync: Option<SyncOutcome>,
}

impl BatchOutcome {
    /// 是否成功。
    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    /// 是否失败。
    pub fn is_failed(&self) -> bool {
        self.status.is_failed()
    }
}

/// 批量结果汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchSummary {
    /// 总任务数。
    pub total: usize,
    /// 成功数。
    pub succeeded: usize,
    /// 失败数。
    pub failed: usize,
    /// 跳过数。
    pub skipped: usize,
    /// 取消数。
    pub cancelled: usize,
}

impl BatchSummary {
    /// 从逐条结果计算汇总。
    pub fn from_outcomes(outcomes: &[BatchOutcome]) -> Self {
        let mut summary = Self {
            total: outcomes.len(),
            ..Self::default()
        };
        for outcome in outcomes {
            match outcome.status {
                BatchStatus::Success => summary.succeeded += 1,
                BatchStatus::Failed { .. } => summary.failed += 1,
                BatchStatus::Skipped { .. } => summary.skipped += 1,
                BatchStatus::Cancelled => summary.cancelled += 1,
            }
        }
        summary
    }
}

/// 一次批量运行的完整报告（结果 + 汇总 + 原始请求/策略，供重试失败项）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchReport {
    /// 本次运行的原始请求（含逐仓操作/策略；重试失败项时保留）。
    pub request: BatchRequest,
    /// 逐任务结果（顺序与 `request.tasks` 一致）。
    pub outcomes: Vec<BatchOutcome>,
    /// 汇总计数。
    pub summary: BatchSummary,
    /// 本次运行总耗时。
    pub elapsed: Duration,
}

impl BatchReport {
    /// 导出 CSV 字符串。列固定为：仓库 / 操作 / 结果 / 耗时 / 错误摘要。
    ///
    /// 采用 RFC 4180 引号转义（字段含逗号、引号、换行时双引号包裹并翻倍
    /// 内部引号）；错误摘要压成单行；耗时格式为毫秒三位小数。
    pub fn to_csv(&self) -> String {
        let mut out = String::from("仓库,操作,结果,耗时,错误摘要\n");
        for outcome in &self.outcomes {
            let repo = outcome.repo.to_string_lossy();
            let operation = outcome.operation.to_string();
            let result = outcome.sync.as_ref().map_or_else(
                || outcome.status.label(),
                |sync| sync.classification.label(),
            );
            let duration = format_duration_ms(outcome.duration);
            let summary = single_line(&outcome.status.summary());
            out.push_str(&csv_field(&repo));
            out.push(',');
            out.push_str(&csv_field(&operation));
            out.push(',');
            out.push_str(&csv_field(result));
            out.push(',');
            out.push_str(&csv_field(&duration));
            out.push(',');
            out.push_str(&csv_field(&summary));
            out.push('\n');
        }
        out
    }

    /// 失败项数量（便捷）。
    pub fn failed_count(&self) -> usize {
        self.summary.failed
    }
}

fn format_duration_ms(duration: Duration) -> String {
    format!("{:.3}ms", duration.as_secs_f64() * 1000.0)
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(repo: &str, status: BatchStatus, duration: Duration) -> BatchOutcome {
        BatchOutcome {
            repo: PathBuf::from(repo),
            operation: Operation::Fetch,
            status,
            duration,
            log: String::new(),
            sync: None,
        }
    }

    #[test]
    fn csv_has_exact_columns_and_escapes_commas_quotes_newlines() {
        let report = BatchReport {
            request: BatchRequest::default(),
            outcomes: vec![
                outcome(
                    r"C:\repos\plain",
                    BatchStatus::Success,
                    Duration::from_millis(12),
                ),
                outcome(
                    r"C:\repos\with,comma",
                    BatchStatus::Failed {
                        error: "fatal: \"boom\", check\nnext line".into(),
                    },
                    Duration::from_micros(1500),
                ),
                outcome(
                    r"C:\repos\skipped",
                    BatchStatus::Skipped {
                        reason: "precheck skipped: dirty: untracked=true, modified=false".into(),
                    },
                    Duration::ZERO,
                ),
                outcome(
                    r"C:\repos\cancelled",
                    BatchStatus::Cancelled,
                    Duration::from_secs(1),
                ),
            ],
            summary: BatchSummary::default(),
            elapsed: Duration::ZERO,
        };
        let csv = report.to_csv();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines[0], "仓库,操作,结果,耗时,错误摘要");
        assert!(
            lines[1].starts_with(r"C:\repos\plain,Fetch,success,12.000ms,"),
            "{csv}"
        );
        assert!(
            lines[2].contains(
                r#""C:\repos\with,comma",Fetch,failed,1.500ms,"fatal: ""boom"", check next line""#
            ),
            "{csv}"
        );
        assert!(
            lines[3].contains(
                r#"C:\repos\skipped,Fetch,skipped,0.000ms,"precheck skipped: dirty: untracked=true, modified=false""#
            ),
            "{csv}"
        );
        assert!(
            lines[4].contains(r"C:\repos\cancelled,Fetch,cancelled,1000.000ms,cancelled"),
            "{csv}"
        );
    }

    #[test]
    fn summary_counts_all_statuses() {
        let outcomes = vec![
            outcome("a", BatchStatus::Success, Duration::ZERO),
            outcome(
                "b",
                BatchStatus::Failed { error: "x".into() },
                Duration::ZERO,
            ),
            outcome(
                "c",
                BatchStatus::Skipped { reason: "y".into() },
                Duration::ZERO,
            ),
            outcome("d", BatchStatus::Cancelled, Duration::ZERO),
        ];
        let summary = BatchSummary::from_outcomes(&outcomes);
        assert_eq!(
            summary,
            BatchSummary {
                total: 4,
                succeeded: 1,
                failed: 1,
                skipped: 1,
                cancelled: 1,
            }
        );
    }
}
