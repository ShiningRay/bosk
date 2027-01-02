//! Checks rerun（issue #68 / docs/plan.md §10.14 P3）。
//!
//! # API 选择（按 GitHub 实际端点）
//! - GitHub Actions 产生的 check run：其 `details_url` / `html_url` 形如
//!   `https://github.com/{owner}/{repo}/actions/runs/{run_id}/job/...`；
//!   失败重跑走 `POST /repos/{owner}/{repo}/actions/runs/{run_id}/rerun-failed-jobs`，
//!   全部重跑走 `POST /repos/{owner}/{repo}/actions/runs/{run_id}/rerun`（无请求体）；
//! - 其它 GitHub App check run：`POST /repos/{owner}/{repo}/check-runs/{check_run_id}/rerequest`
//!   （无请求体；GitHub 只允许对同一 App 创建的 check run 重新请求）；
//! - 没有 workflow run id 或 check run id 的条目跳过（[`RerunPlan::skipped`]）。
//!
//! # 红线
//! - 本模块只构造并发送请求；**绝不自动调用**，必须由 UI 显式确认后触发；
//! - 同一 workflow run 去重（多个失败 job 只触发一次 run 级重跑）。

use crate::client::GitHubClient;
use crate::error::GitHubError;
use crate::models::{CheckRun, CheckStatus};

/// 重跑模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RerunMode {
    /// 只重跑失败的 checks / jobs。
    #[default]
    FailedOnly,
    /// 重跑全部 checks / jobs。
    All,
}

impl RerunMode {
    pub const ALL: [RerunMode; 2] = [Self::FailedOnly, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FailedOnly => "failed_only",
            Self::All => "all",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FailedOnly => "重跑失败 checks",
            Self::All => "重跑全部 checks",
        }
    }
}

/// 单个 rerun 请求（method + path，无请求体）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RerunRequest {
    /// `POST /repos/{owner}/{repo}/check-runs/{check_run_id}/rerequest`。
    CheckRunRerequest { check_run_id: u64 },
    /// `POST /repos/{owner}/{repo}/actions/runs/{run_id}/rerun[-failed-jobs]`。
    WorkflowRerun { run_id: u64, failed_only: bool },
}

impl RerunRequest {
    pub fn method(&self) -> &'static str {
        "POST"
    }

    pub fn path(&self, owner: &str, repo: &str) -> String {
        match self {
            Self::CheckRunRerequest { check_run_id } => {
                format!("/repos/{owner}/{repo}/check-runs/{check_run_id}/rerequest")
            }
            Self::WorkflowRerun {
                run_id,
                failed_only,
            } => {
                let suffix = if *failed_only {
                    "rerun-failed-jobs"
                } else {
                    "rerun"
                };
                format!("/repos/{owner}/{repo}/actions/runs/{run_id}/{suffix}")
            }
        }
    }

    /// 请求体：两类端点均不需要请求体（空字节）。
    pub fn body(&self) -> &'static [u8] {
        b""
    }

    pub fn describe(&self) -> String {
        match self {
            Self::CheckRunRerequest { check_run_id } => {
                format!("check-run #{check_run_id} rerequest")
            }
            Self::WorkflowRerun {
                run_id,
                failed_only,
            } => {
                if *failed_only {
                    format!("workflow run #{run_id} rerun-failed-jobs")
                } else {
                    format!("workflow run #{run_id} rerun")
                }
            }
        }
    }
}

/// 一次 rerun 的计划（纯函数结果，便于 mock 断言与 UI 预览）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RerunPlan {
    pub mode: RerunMode,
    pub requests: Vec<RerunRequest>,
    /// 无法 rerun 的 check 名（无 workflow run id 且无 check run id）。
    pub skipped: Vec<String>,
}

impl RerunPlan {
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    pub fn len(&self) -> usize {
        self.requests.len()
    }

    /// 面向确认对话框的计划摘要（列出将发送的请求）。
    pub fn summary(&self) -> String {
        if self.requests.is_empty() {
            return "没有可 rerun 的 checks".to_string();
        }
        let items: Vec<String> = self.requests.iter().map(RerunRequest::describe).collect();
        let skipped = if self.skipped.is_empty() {
            String::new()
        } else {
            format!(
                "；跳过 {} 条（缺少 run/check id）：{}",
                self.skipped.len(),
                self.skipped.join(", ")
            )
        };
        format!(
            "{}：将发送 {} 个 POST 请求：{}{skipped}",
            self.mode.label(),
            self.requests.len(),
            items.join("；")
        )
    }
}

/// 从 check run 的 `details_url` / `html_url` 中解析 GitHub Actions workflow
/// run id（`.../actions/runs/<run_id>/...`）。
pub fn extract_workflow_run_id(url: &str) -> Option<u64> {
    let marker = "/actions/runs/";
    let start = url.find(marker)? + marker.len();
    let rest = &url[start..];
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().filter(|id| *id > 0)
}

fn run_state_for(run: &CheckRun) -> crate::models::CheckState {
    run.state()
}

fn workflow_url(run: &CheckRun) -> Option<&str> {
    run.details_url
        .as_deref()
        .filter(|url| extract_workflow_run_id(url).is_some())
        .or_else(|| {
            run.html_url
                .as_deref()
                .filter(|url| extract_workflow_run_id(url).is_some())
        })
}

/// 根据 checks 快照与模式生成 rerun 计划（纯函数，不发请求）。
///
/// - [`RerunMode::FailedOnly`] 只选择失败类 check runs；
/// - [`RerunMode::All`] 选择全部 check runs；
/// - workflow run 按 run id 去重；没有 workflow run id 的 check run 使用
///   `check-runs/{id}/rerequest`；两者都没有则记入 `skipped`。
pub fn plan_check_rerun(checks: &CheckStatus, mode: RerunMode) -> RerunPlan {
    let mut requests: Vec<RerunRequest> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut workflow_seen: Vec<u64> = Vec::new();

    for run in &checks.check_runs {
        if mode == RerunMode::FailedOnly && !run_state_for(run).is_failure() {
            continue;
        }
        if let Some(run_id) = workflow_url(run).and_then(extract_workflow_run_id) {
            if !workflow_seen.contains(&run_id) {
                workflow_seen.push(run_id);
                requests.push(RerunRequest::WorkflowRerun {
                    run_id,
                    failed_only: mode == RerunMode::FailedOnly,
                });
            }
            continue;
        }
        if let Some(check_run_id) = run.id.filter(|id| *id > 0) {
            if !requests.contains(&RerunRequest::CheckRunRerequest { check_run_id }) {
                requests.push(RerunRequest::CheckRunRerequest { check_run_id });
            }
            continue;
        }
        skipped.push(if run.name.is_empty() {
            "未命名 check".to_string()
        } else {
            run.name.clone()
        });
    }

    RerunPlan {
        mode,
        requests,
        skipped,
    }
}

/// 执行 rerun 计划：按顺序发送每个请求；返回成功发送的请求数。
/// 任一请求失败立即返回该错误（已发送的请求不会回滚）。
pub fn execute_rerun_plan(
    client: &GitHubClient,
    owner: &str,
    repo: &str,
    plan: &RerunPlan,
) -> Result<usize, GitHubError> {
    let mut sent = 0usize;
    for request in &plan.requests {
        let path = request.path(owner, repo);
        client.post_empty(&path)?;
        sent += 1;
    }
    Ok(sent)
}

impl GitHubClient {
    /// 单个 check run 重新请求：`POST .../check-runs/{id}/rerequest`。
    pub fn rerequest_check_run(
        &self,
        owner: &str,
        repo: &str,
        check_run_id: u64,
    ) -> Result<(), GitHubError> {
        let request = RerunRequest::CheckRunRerequest { check_run_id };
        self.post_empty(&request.path(owner, repo))
    }

    /// 重跑 GitHub Actions workflow run（失败 job 或全部）。
    pub fn rerun_workflow_run(
        &self,
        owner: &str,
        repo: &str,
        run_id: u64,
        mode: RerunMode,
    ) -> Result<(), GitHubError> {
        let request = RerunRequest::WorkflowRerun {
            run_id,
            failed_only: mode == RerunMode::FailedOnly,
        };
        self.post_empty(&request.path(owner, repo))
    }

    /// 按模式从 checks 快照规划并执行 rerun（写操作，必须由 UI 显式确认触发）。
    pub fn rerun_checks(
        &self,
        owner: &str,
        repo: &str,
        checks: &CheckStatus,
        mode: RerunMode,
    ) -> Result<RerunPlan, GitHubError> {
        let plan = plan_check_rerun(checks, mode);
        execute_rerun_plan(self, owner, repo, &plan)?;
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CheckState;

    fn run(
        id: Option<u64>,
        name: &str,
        status: &str,
        conclusion: Option<&str>,
        details_url: Option<&str>,
    ) -> CheckRun {
        CheckRun {
            id,
            name: name.to_string(),
            status: status.to_string(),
            conclusion: conclusion.map(str::to_string),
            details_url: details_url.map(str::to_string),
            html_url: None,
            started_at: None,
            completed_at: None,
        }
    }

    #[test]
    fn extract_workflow_run_id_parses_actions_urls() {
        assert_eq!(
            extract_workflow_run_id("https://github.com/o/r/actions/runs/123456/job/789"),
            Some(123456)
        );
        assert_eq!(
            extract_workflow_run_id("https://ghe.example.com/o/r/actions/runs/42"),
            Some(42)
        );
        assert_eq!(
            extract_workflow_run_id("https://github.com/o/r/pull/1"),
            None
        );
        assert_eq!(
            extract_workflow_run_id("https://github.com/o/r/actions/runs/abc"),
            None
        );
    }

    #[test]
    fn plan_failed_only_groups_workflow_runs_and_uses_check_run_rerequest() {
        let checks = CheckStatus::from_check_runs(vec![
            run(
                Some(10),
                "build",
                "completed",
                Some("success"),
                Some("https://github.com/o/r/actions/runs/500/job/1"),
            ),
            run(
                Some(11),
                "test-a",
                "completed",
                Some("failure"),
                Some("https://github.com/o/r/actions/runs/500/job/2"),
            ),
            run(
                Some(12),
                "test-b",
                "completed",
                Some("timed_out"),
                Some("https://github.com/o/r/actions/runs/500/job/3"),
            ),
            run(Some(21), "lint-app", "completed", Some("failure"), None),
            run(Some(22), "ok-app", "completed", Some("success"), None),
            run(None, "mystery", "completed", Some("failure"), None),
        ]);
        let plan = plan_check_rerun(&checks, RerunMode::FailedOnly);
        assert_eq!(
            plan.requests,
            vec![
                RerunRequest::WorkflowRerun {
                    run_id: 500,
                    failed_only: true
                },
                RerunRequest::CheckRunRerequest { check_run_id: 21 },
            ]
        );
        assert_eq!(plan.skipped, vec!["mystery".to_string()]);
        assert_eq!(
            plan.requests[0].path("o", "r"),
            "/repos/o/r/actions/runs/500/rerun-failed-jobs"
        );
        assert_eq!(
            plan.requests[1].path("o", "r"),
            "/repos/o/r/check-runs/21/rerequest"
        );
        assert!(plan.summary().contains("rerun-failed-jobs"));
    }

    #[test]
    fn plan_all_uses_rerun_endpoint_and_check_run_rerequest_for_every_run() {
        let checks = CheckStatus::from_check_runs(vec![
            run(
                Some(1),
                "build",
                "completed",
                Some("success"),
                Some("https://github.com/o/r/actions/runs/700/job/1"),
            ),
            run(
                Some(2),
                "test",
                "completed",
                Some("failure"),
                Some("https://github.com/o/r/actions/runs/700/job/2"),
            ),
            run(Some(3), "other", "completed", Some("success"), None),
        ]);
        let plan = plan_check_rerun(&checks, RerunMode::All);
        assert_eq!(
            plan.requests,
            vec![
                RerunRequest::WorkflowRerun {
                    run_id: 700,
                    failed_only: false
                },
                RerunRequest::CheckRunRerequest { check_run_id: 3 },
            ]
        );
        assert_eq!(
            plan.requests[0].path("o", "r"),
            "/repos/o/r/actions/runs/700/rerun"
        );
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn plan_with_no_checks_or_no_failures_is_empty() {
        let empty = CheckStatus::from_check_runs(vec![]);
        assert!(plan_check_rerun(&empty, RerunMode::FailedOnly).is_empty());
        assert!(plan_check_rerun(&empty, RerunMode::All).is_empty());

        let all_green = CheckStatus::from_check_runs(vec![run(
            Some(1),
            "build",
            "completed",
            Some("success"),
            Some("https://github.com/o/r/actions/runs/9/job/1"),
        )]);
        assert_eq!(all_green.state, CheckState::Success);
        assert!(plan_check_rerun(&all_green, RerunMode::FailedOnly).is_empty());
        assert_eq!(plan_check_rerun(&all_green, RerunMode::All).len(), 1);
    }

    #[test]
    fn request_body_is_empty_and_method_is_post() {
        let request = RerunRequest::CheckRunRerequest { check_run_id: 5 };
        assert_eq!(request.method(), "POST");
        assert!(request.body().is_empty());
        let workflow = RerunRequest::WorkflowRerun {
            run_id: 8,
            failed_only: true,
        };
        assert_eq!(workflow.method(), "POST");
        assert!(workflow.body().is_empty());
    }
}
