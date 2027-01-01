//! 与系统 git CLI 的对照校验（docs/plan.md §6.2「辅以 git rev-list 结果
//! 缓存校验」；issue #10 验收：count 与哈希顺序一致）。
//!
//! 独立模块形态：可脱离引擎实例直接校验任意 [`CommitRow`] 序列；trait 上
//! 另有便捷方法 [`crate::GitEngine::verify_against_git_cli`]（转发到本模块）。
//! 需要 PATH 中的 `git`；1M 仓库全量 rev-list 约数十秒，用 `git_scope_limit`
//! 限制 git 侧条数与引擎窗口对齐。

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use crate::model::CommitRow;

/// `git rev-list` 输出的哈希序列。`order` 直接传 `--topo-order` /
/// `--date-order`；传 `None` 为默认顺序。
fn rev_list(repo: &Path, order: Option<&str>, extra: &[&str]) -> Result<Vec<String>, String> {
    let mut args: Vec<&str> = vec!["rev-list"];
    if let Some(order) = order {
        args.push(order);
    }
    args.extend_from_slice(extra);
    args.push("HEAD");
    let out = Command::new("git")
        .args(&args)
        .current_dir(repo)
        .output()
        .map_err(|err| format!("spawn git rev-list: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// `git rev-list --parents`：每行 `child parent1 parent2...`。
fn rev_list_parents(repo: &Path, max_count: usize) -> Result<Vec<(String, Vec<String>)>, String> {
    let out = Command::new("git")
        .args([
            "rev-list",
            "--parents",
            "--max-count",
            &max_count.to_string(),
            "HEAD",
        ])
        .current_dir(repo)
        .output()
        .map_err(|err| format!("spawn git rev-list --parents: {err}"))?;
    if !out.status.success() {
        return Err(format!(
            "git rev-list --parents failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let child = parts.next()?.to_string();
            Some((child, parts.map(String::from).collect()))
        })
        .collect())
}

/// 校验报告（如实记录每项对齐结果，供 bench 输出与测试断言）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub engine_count: usize,
    pub git_count: usize,
    pub count_ok: bool,
    /// 引擎首条 == git rev-list 首条（== HEAD）。
    pub first_hash_ok: bool,
    /// 哈希集合完全一致。
    pub set_ok: bool,
    /// 与 `git rev-list --date-order` 逐位一致（时间单调仓库成立）。
    pub date_order_ok: bool,
    /// 引擎序满足「每个父提交的所有子提交先于它出现」。
    pub children_before_parents_ok: bool,
    pub git_error: Option<String>,
}

impl VerifyReport {
    pub fn all_ok(&self) -> bool {
        self.count_ok
            && self.first_hash_ok
            && self.set_ok
            && self.date_order_ok
            && self.children_before_parents_ok
    }
}

/// 用系统 git CLI 对照校验引擎输出。`rows` 为完整引擎窗口（须已读到 Done）。
pub fn verify_against_git_cli(
    repo: &Path,
    rows: &[CommitRow],
    git_scope_limit: usize,
) -> VerifyReport {
    let engine_hashes: Vec<String> = rows.iter().map(|r| r.oid.to_string()).collect();
    let mut report = VerifyReport {
        engine_count: rows.len(),
        ..Default::default()
    };
    let limit_s = git_scope_limit.to_string();

    // count：`git rev-list --count --max-count=N HEAD`。
    match rev_list(repo, None, &["--count", "--max-count", &limit_s]) {
        Ok(lines) => {
            report.git_count = lines.first().and_then(|l| l.parse().ok()).unwrap_or(0);
            report.count_ok = report.git_count == rows.len();
        }
        Err(err) => {
            report.git_error = Some(err);
            return report;
        }
    }

    if let Some(first) = engine_hashes.first() {
        report.first_hash_ok = rev_list(repo, None, &["--max-count", "1"])
            .map(|git| git.first().map(String::as_str) == Some(first.as_str()))
            .unwrap_or(false);
    }

    // 集合一致（引擎条数范围内）。
    match rev_list(repo, None, &["--max-count", &limit_s]) {
        Ok(git_hashes) => {
            let mut a = engine_hashes.clone();
            a.sort_unstable();
            let mut b: Vec<&str> = git_hashes.iter().map(String::as_str).collect();
            b.sort_unstable();
            report.set_ok = a == b;
            // date-order 逐位对照（引擎即按该语义流式产出）。
            if let Ok(date_order) = rev_list(repo, Some("--date-order"), &["--max-count", &limit_s])
            {
                report.date_order_ok = engine_hashes
                    .iter()
                    .map(String::as_str)
                    .eq(date_order.iter().map(String::as_str));
            }
        }
        Err(err) => {
            report.git_error = Some(err);
            return report;
        }
    }

    // 子先父后：以 git 视角的父子图为准（--max-count 内）。
    if let Ok(log) = rev_list_parents(repo, git_scope_limit) {
        let position: HashMap<&str, usize> = engine_hashes
            .iter()
            .enumerate()
            .map(|(i, h)| (h.as_str(), i))
            .collect();
        report.children_before_parents_ok = log.iter().all(|(child, parents)| {
            parents.iter().all(
                |p| match (position.get(child.as_str()), position.get(p.as_str())) {
                    (Some(&c), Some(&p)) => c < p, // 子提交位置更靠前
                    // 引擎窗口外的条目不参与判断。
                    _ => true,
                },
            )
        });
    }
    report
}

/// 便捷序列化一行摘要（bench/日志用）。
pub fn summarize(report: &VerifyReport) -> String {
    let _ = std::io::stderr().flush();
    format!(
        "verify: engine={} git={} count_ok={} first_ok={} set_ok={} date_order_ok={} children_first_ok={} err={:?}",
        report.engine_count,
        report.git_count,
        report.count_ok,
        report.first_hash_ok,
        report.set_ok,
        report.date_order_ok,
        report.children_before_parents_ok,
        report.git_error
    )
}
