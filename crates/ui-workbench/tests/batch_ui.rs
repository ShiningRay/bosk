//! 批量操作 UI 集成测试（issue #89 验收）：
//! - 真实临时 git 仓库 + 本地 bare 远端全链路：选择仓库 → Operation →
//!   dry-run 预检表（五类条件 + 策略改写 + plan 命令序列）→ 后台运行 →
//!   结果表 / 展开日志 → 重试失败项 → CSV 导出；
//! - 取消运行中任务（真实慢 git 包装器终止在途进程）；
//! - 事件限频（≤30 次/秒回调断言）；
//! - 批量三不（无隐式 force / 不删除 / 只触碰选择集）；
//! - Quick Sync Conflict / PopConflict 真实冲突结果与打开冲突面板；
//! - GPUI 面板 + Workspace 扫描选择 + 真实点击全链路与多标签上下文。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use batch_engine::{DirtyPolicy, IssuePolicy, Operation, SyncClassification, SyncState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, VisualContext as _};
use ui_workbench::batch_ui::{
    BATCH_EVENT_CALLBACKS_PER_SECOND, BatchUiConfig, BatchUiModel, IssueKind, OperationChoice,
    conflict_kind,
};
use ui_workbench::{
    BatchPanel, BatchPanelRegistry, WorkspaceHub, WorkspaceHubConfig, install_workspace_hub,
};

// ---------------------------------------------------------------------------
// 真实 git 夹具
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-batch-ui-it-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_AUTHOR_NAME", "Bosk Batch Test")
        .env("GIT_AUTHOR_EMAIL", "batch@bosk.local")
        .env("GIT_COMMITTER_NAME", "Bosk Batch Test")
        .env("GIT_COMMITTER_EMAIL", "batch@bosk.local")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn git")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = run_git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} in {} failed:\nstdout:\n{}\nstderr:\n{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .replace("\r\n", "\n")
        .trim()
        .to_string()
}

fn write_file(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir -p");
    }
    fs::write(path, content).expect("write file");
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.email", "batch@bosk.local"]);
    git_ok(dir, &["config", "user.name", "Bosk Batch Test"]);
    git_ok(dir, &["config", "core.autocrlf", "false"]);
    git_ok(dir, &["config", "core.eol", "lf"]);
    git_ok(dir, &["config", "commit.gpgsign", "false"]);
    git_ok(dir, &["config", "tag.gpgsign", "false"]);
}

fn commit_file(dir: &Path, rel: &str, content: &str, message: &str) {
    write_file(dir, rel, content);
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", message, "-q"]);
}

/// 建 bare 远端 + seed 仓库（含一个提交）并 push。
fn create_bare_with_seed(root: &Path) -> PathBuf {
    let bare = root.join("remote.git");
    fs::create_dir_all(&bare).expect("mkdir bare");
    git_ok(&bare, &["init", "--bare", "-b", "main"]);
    let seed = root.join("seed");
    init_repo(&seed);
    commit_file(&seed, "base.txt", "base\n", "base commit");
    git_ok(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git_ok(&seed, &["push", "-u", "origin", "main"]);
    bare
}

fn clone_from(bare: &Path, dir: &Path) {
    let parent = dir.parent().expect("parent");
    fs::create_dir_all(parent).expect("mkdir parent");
    let out = Command::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "clone",
            "-q",
            bare.to_str().unwrap(),
            dir.to_str().unwrap(),
        ])
        .current_dir(parent)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git clone");
    assert!(
        out.status.success(),
        "git clone failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    git_ok(dir, &["config", "user.email", "batch@bosk.local"]);
    git_ok(dir, &["config", "user.name", "Bosk Batch Test"]);
    git_ok(dir, &["config", "core.autocrlf", "false"]);
    git_ok(dir, &["config", "core.eol", "lf"]);
    git_ok(dir, &["config", "commit.gpgsign", "false"]);
}

fn status_of(model: &BatchUiModel, repo: &Path) -> (String, String) {
    let report = model.report().expect("report");
    let outcome = report
        .outcomes
        .iter()
        .find(|outcome| outcome.repo == repo)
        .unwrap_or_else(|| panic!("missing outcome for {}", repo.display()));
    (outcome.status.label().to_string(), outcome.status.summary())
}

// ---------------------------------------------------------------------------
// 1) 全链路：五类预检 + 策略改写 + dry-run 命令 + 运行 + 日志 + 重试 + CSV
// ---------------------------------------------------------------------------

#[test]
fn batch_model_full_chain_precheck_policies_run_logs_retry_csv() {
    let root = TempDir::new("full-chain");
    let bare = create_bare_with_seed(&root.path);

    let clean = root.path.join("repos/clean");
    let dirty = root.path.join("repos/dirty");
    let detached = root.path.join("repos/detached");
    let in_progress = root.path.join("repos/in-progress");
    let no_upstream = root.path.join("repos/no-upstream");
    let submodule_dirty = root.path.join("repos/submodule-dirty");
    let broken = root.path.join("repos/broken-remote");
    let outside = root.path.join("repos/outside-selection");

    for repo in [&clean, &dirty, &detached, &in_progress, &broken, &outside] {
        clone_from(&bare, repo);
    }
    // dirty: 未跟踪文件（dirty 预检条件）。
    write_file(&dirty, "dirty.txt", "untracked change\n");
    // detached HEAD。
    git_ok(&detached, &["checkout", "--detach", "HEAD"]);
    // 进行中操作（rebase-merge 状态目录）。
    fs::create_dir_all(in_progress.join(".git/rebase-merge")).expect("mkdir rebase-merge");
    // 无 upstream 的本地仓库。
    init_repo(&no_upstream);
    commit_file(&no_upstream, "local.txt", "local only\n", "local commit");
    // submodule 脏（真实 submodule，工作区有改动）。
    let sub_origin = root.path.join("repos/sub-origin");
    init_repo(&sub_origin);
    commit_file(&sub_origin, "sub.txt", "sub base\n", "sub base");
    clone_from(&bare, &submodule_dirty);
    git_ok(
        &submodule_dirty,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "libs/sub",
        ],
    );
    git_ok(&submodule_dirty, &["commit", "-m", "add submodule", "-q"]);
    write_file(&submodule_dirty.join("libs/sub"), "sub.txt", "sub dirty\n");
    // broken remote 指向不存在路径 → fetch 失败（重试项）。
    git_ok(
        &broken,
        &[
            "remote",
            "set-url",
            "origin",
            root.path.join("missing-remote.git").to_str().unwrap(),
        ],
    );
    // outside 不被选中（其远端跟踪 ref 应在任何批量运行后保持旧值）。
    let outside_old = git_ok(&outside, &["rev-parse", "refs/remotes/origin/main"]);

    let config = BatchUiConfig {
        max_concurrency: 4,
        event_window: Duration::from_millis(5),
        ..BatchUiConfig::default()
    };
    let mut model = BatchUiModel::new(config).expect("model");
    model.sync_context(
        None,
        &[
            clean.clone(),
            dirty.clone(),
            detached.clone(),
            in_progress.clone(),
            no_upstream.clone(),
            submodule_dirty.clone(),
            broken.clone(),
            outside.clone(),
        ],
    );
    assert_eq!(model.available_count(), 8);
    assert!(
        model.selected_repos().is_empty(),
        "扫描结果不得自动选择仓库"
    );

    // 选择五类预检条件仓库（PullRebase 对全部问题默认阻塞/跳过）。
    for repo in [
        &dirty,
        &detached,
        &in_progress,
        &no_upstream,
        &submodule_dirty,
    ] {
        assert!(model.select_repo(repo));
    }
    model.set_operation(OperationChoice::PullRebase);
    let dry = model.dry_run_now();
    assert_eq!(dry.rows.len(), 5);

    let rows = model.precheck_display_rows();
    let row_for = |repo: &Path| {
        rows.iter()
            .find(|row| row.repo == repo)
            .unwrap_or_else(|| panic!("no precheck row for {}", repo.display()))
    };
    let dirty_row = row_for(&dirty);
    assert!(
        dirty_row
            .issues
            .iter()
            .any(|issue| issue.starts_with("dirty:")),
        "dirty row issues: {:?}",
        dirty_row.issues
    );
    assert_eq!(dirty_row.decision, "Skip");
    assert!(
        dirty_row.decision_detail.contains("dirty"),
        "{}",
        dirty_row.decision_detail
    );
    assert!(
        dirty_row.commands.is_empty(),
        "Skip 行不应有命令：{:?}",
        dirty_row.commands
    );

    let detached_row = row_for(&detached);
    assert!(
        detached_row
            .issues
            .iter()
            .any(|issue| issue.starts_with("detached_head:")),
        "{:?}",
        detached_row.issues
    );
    assert_eq!(detached_row.decision, "Skip");
    assert!(detached_row.commands.is_empty());

    let in_progress_row = row_for(&in_progress);
    assert!(
        in_progress_row
            .issues
            .iter()
            .any(|issue| issue.starts_with("in_progress:")),
        "{:?}",
        in_progress_row.issues
    );
    assert_eq!(in_progress_row.decision, "Skip");

    let no_upstream_row = row_for(&no_upstream);
    assert!(
        no_upstream_row
            .issues
            .iter()
            .any(|issue| issue.starts_with("no_upstream:")),
        "{:?}",
        no_upstream_row.issues
    );
    assert_eq!(no_upstream_row.decision, "Skip");

    let submodule_row = row_for(&submodule_dirty);
    assert!(
        submodule_row
            .issues
            .iter()
            .any(|issue| issue.starts_with("submodule_dirty:")),
        "submodule row issues: {:?}",
        submodule_row.issues
    );
    assert_eq!(submodule_row.decision, "Skip");

    // 改策略：dirty Skip → AutoStash → RunWithAutoStash + 精确命令序列。
    assert_eq!(model.cycle_dirty_policy(&dirty), DirtyPolicy::AutoStash);
    let rows = model.precheck_display_rows();
    let dirty_row = rows
        .iter()
        .find(|row| row.repo == dirty)
        .expect("dirty row");
    assert_eq!(dirty_row.decision, "RunWithAutoStash");
    let commands = model
        .dry_run()
        .unwrap()
        .rows
        .iter()
        .find(|row| row.repo == dirty)
        .unwrap()
        .commands
        .iter()
        .map(|command| command.shell_display())
        .collect::<Vec<_>>();
    assert_eq!(
        commands,
        vec![
            "git stash push --include-untracked --message bosk-batch-autostash".to_string(),
            "git pull --progress --no-edit --rebase origin".to_string(),
            "git stash pop".to_string(),
        ],
        "AutoStash Pull 的 dry-run 精确命令序列"
    );
    // 再切 Fail → Fail 决策且无命令。
    assert_eq!(model.cycle_dirty_policy(&dirty), DirtyPolicy::Fail);
    let rows = model.precheck_display_rows();
    let dirty_row = rows
        .iter()
        .find(|row| row.repo == dirty)
        .expect("dirty row");
    assert_eq!(dirty_row.decision, "Fail");
    assert!(dirty_row.commands.is_empty());
    // 其他问题改 Fail：detached_head → Fail。
    assert_eq!(
        model.cycle_issue_policy(&detached, IssueKind::DetachedHead),
        IssuePolicy::Fail
    );
    let rows = model.precheck_display_rows();
    let detached_row = rows
        .iter()
        .find(|row| row.repo == detached)
        .expect("detached row");
    assert_eq!(detached_row.decision, "Fail");
    assert!(detached_row.decision_detail.contains("detached_head"));

    // 操作切换后 dry-run 行即时重算（缓存预检快照），选择集变更则要求重新预检。
    model.set_operation(OperationChoice::Status);
    let rows = model.precheck_display_rows();
    // Status 只读，不因脏/无 upstream 阻塞 → 全部 Run。
    assert!(rows.iter().all(|row| row.decision == "Run"), "{rows:?}");
    assert!(rows.iter().all(|row| row.commands
        == vec!["git status --porcelain=v2 --branch --untracked-files=normal".to_string()]));
    assert!(
        model
            .dry_run_now()
            .rows
            .iter()
            .all(|row| row.commands.len() == 1)
    );

    // 正式运行：选择 clean / broken / dirty，Fetch（不写工作区，dirty 不阻塞）。
    model.clear_selection();
    assert!(model.dry_run().is_none(), "选择集变更后旧 dry-run 失效");
    assert!(model.select_repo(&clean));
    assert!(model.select_repo(&broken));
    assert!(model.select_repo(&dirty));
    model.set_operation(OperationChoice::Fetch);
    let dry_fetch = model.dry_run_now();
    assert_eq!(dry_fetch.rows.len(), 3);
    assert!(dry_fetch.rows.iter().all(|row| {
        row.commands
            .iter()
            .map(|command| command.shell_display())
            .collect::<Vec<_>>()
            == vec!["git fetch --progress origin".to_string()]
    }));
    // 请求只含选择集三项，顺序 = 选择顺序。
    let request = model.build_request();
    assert_eq!(
        request
            .tasks
            .iter()
            .map(|task| task.repo.clone())
            .collect::<Vec<_>>(),
        vec![clean.clone(), broken.clone(), dirty.clone()]
    );
    assert!(request.tasks.iter().all(|task| task.repo != outside));

    model.start_run().expect("start run");
    assert!(model.is_running());
    assert!(
        model.wait_for_idle(Duration::from_secs(40)),
        "run did not finish; phase={:?}",
        model.phase()
    );
    assert!(!model.is_busy());
    // 事件限频断言（回调时间戳任意滚动 1 秒 ≤30 次）。
    assert!(
        model.event_callback_count() >= 1,
        "expected at least one throttled event batch"
    );
    assert!(
        model.max_callbacks_in_rolling_second() <= BATCH_EVENT_CALLBACKS_PER_SECOND,
        "event callbacks exceeded 30/s: max={}",
        model.max_callbacks_in_rolling_second()
    );
    assert_eq!(
        model.events_applied(),
        3 * 3 + 2,
        "RunStarted + 3×(Prechecked+Started+Finished) + RunFinished"
    );

    let report = model.report().expect("report").clone();
    assert_eq!(report.outcomes.len(), 3);
    assert_eq!(status_of(&model, &clean).0, "success");
    assert_eq!(status_of(&model, &broken).0, "failed");
    assert_eq!(status_of(&model, &dirty).0, "success");
    assert!(
        status_of(&model, &broken).1.contains("fatal") || !status_of(&model, &broken).1.is_empty()
    );
    // 未选中仓库绝不被触碰（远端跟踪 ref 保持旧值）。
    assert_eq!(
        git_ok(&outside, &["rev-parse", "refs/remotes/origin/main"]),
        outside_old,
        "batch run must not touch repositories outside the selection set"
    );

    // 展开日志：逐仓日志含实际命令与 git 输出；再次点击收起。
    let clean_index = report
        .outcomes
        .iter()
        .position(|outcome| outcome.repo == clean)
        .expect("clean index");
    assert!(model.toggle_log_at(clean_index).is_some());
    assert!(model.is_log_expanded(&clean));
    let logs = model.expanded_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].0, clean);
    assert!(
        logs[0].1.contains("$ git fetch --progress origin"),
        "log should contain executed command: {}",
        logs[0].1
    );
    assert!(model.toggle_log_at(clean_index).is_some());
    assert!(model.expanded_logs().is_empty());

    // 重试失败项：修复 broken remote 后再重试 → 只重试失败仓库且成功。
    assert_eq!(report.failed_count(), 1);
    git_ok(
        &broken,
        &["remote", "set-url", "origin", bare.to_str().unwrap()],
    );
    model.retry_failed_async().expect("start retry");
    assert!(
        model.wait_for_idle(Duration::from_secs(40)),
        "retry did not finish"
    );
    let retried = model.report().expect("retried report").clone();
    assert_eq!(
        retried.outcomes.len(),
        1,
        "retry_failed only retries failed tasks"
    );
    assert_eq!(retried.outcomes[0].repo, broken);
    assert!(retried.outcomes[0].is_success());
    assert_eq!(retried.request.tasks.len(), 1);
    assert_eq!(retried.request.tasks[0].repo, broken);

    // CSV 导出：写入指定路径，内容与 batch-engine to_csv 完全一致。
    let csv_path = root.path.join("exports/batch-report.csv");
    let bytes = model.export_csv_to(&csv_path).expect("export csv");
    let csv = fs::read_to_string(&csv_path).expect("read csv");
    assert_eq!(csv, retried.to_csv());
    assert_eq!(bytes, csv.len());
    let lines = csv.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "仓库,操作,结果,耗时,错误摘要");
    assert_eq!(lines.len(), 2);
    assert!(lines[1].contains("broken-remote"), "{csv}");
    assert!(lines[1].contains(",Fetch,success,"), "{csv}");
}

// ---------------------------------------------------------------------------
// 2) 批量三不：无隐式 force / 不删除 / 只触碰选择集
// ---------------------------------------------------------------------------

#[test]
fn batch_model_three_no_explicit_selection_no_force_no_delete() {
    let root = TempDir::new("three-no");
    let bare = create_bare_with_seed(&root.path);
    let repo_a = root.path.join("repos/a");
    let repo_b = root.path.join("repos/b");
    let outside = root.path.join("repos/outside");
    for repo in [&repo_a, &repo_b, &outside] {
        clone_from(&bare, repo);
    }
    // 远端前进一个提交（若被 fetch 会更新远端跟踪 ref）。
    let seed = root.path.join("seed");
    commit_file(&seed, "remote.txt", "remote update\n", "remote update");
    git_ok(&seed, &["push", "origin", "main"]);
    let new_remote = git_ok(&seed, &["rev-parse", "HEAD"]);
    let outside_old = git_ok(&outside, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(outside_old, new_remote);

    let mut model = BatchUiModel::new(BatchUiConfig::default()).expect("model");
    model.sync_context(None, &[repo_a.clone(), repo_b.clone(), outside.clone()]);
    assert!(model.select_repo(&repo_a));
    assert!(model.select_repo(&repo_b));

    // 所有 Operation 的安全默认计划：无 force / prune / 删除类命令。
    for choice in OperationChoice::ALL {
        let plan = choice
            .operation_for(false)
            .plan()
            .into_iter()
            .map(|command| command.shell_display())
            .collect::<Vec<_>>()
            .join(" ");
        for forbidden in [
            "--force",
            "--force-with-lease",
            "--prune",
            "prune",
            "clean",
            "stash drop",
            "reset --hard",
            "branch -D",
            " rm ",
        ] {
            assert!(
                !plan.contains(forbidden),
                "operation {choice:?} plan must not contain {forbidden:?}: {plan}"
            );
        }
    }

    // Push 默认不开启 force-with-lease；请求只含选择集。
    model.set_operation(OperationChoice::Push);
    assert!(model.force_with_lease_repos().is_empty());
    let request = model.build_request();
    assert_eq!(
        request
            .tasks
            .iter()
            .map(|task| task.repo.clone())
            .collect::<Vec<_>>(),
        vec![repo_a.clone(), repo_b.clone()]
    );
    assert!(
        request
            .tasks
            .iter()
            .all(|task| task.operation == Operation::push())
    );
    assert!(request.tasks.iter().all(|task| task.repo != outside));
    let dry = model.dry_run_now();
    for row in &dry.rows {
        let commands = row
            .commands
            .iter()
            .map(|command| command.shell_display())
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            vec!["git push --progress origin HEAD".to_string()],
            "default Push must not include --force-with-lease; row={:?}",
            row
        );
    }

    // 逐仓显式开启：只影响该仓库，其余仓库仍无 force。
    assert!(model.toggle_force_with_lease(&repo_a));
    assert_eq!(model.force_with_lease_repos(), vec![repo_a.clone()]);
    let request = model.build_request();
    assert_eq!(
        request.tasks[0].operation,
        Operation::Push {
            force_with_lease: true
        }
    );
    assert_eq!(request.tasks[1].operation, Operation::push());
    let dry = model.dry_run_now();
    let row_a = dry.rows.iter().find(|row| row.repo == repo_a).unwrap();
    let row_b = dry.rows.iter().find(|row| row.repo == repo_b).unwrap();
    assert!(
        row_a.commands[0]
            .shell_display()
            .contains("--force-with-lease")
    );
    assert!(!row_b.commands[0].shell_display().contains("--force"));
    // 关闭后恢复默认。
    assert!(!model.toggle_force_with_lease(&repo_a));
    assert!(model.force_with_lease_repos().is_empty());
    // 切换操作清空显式 force 开关（避免遗留危险开关）。
    assert!(model.toggle_force_with_lease(&repo_a));
    model.set_operation(OperationChoice::Fetch);
    model.set_operation(OperationChoice::Push);
    assert!(model.force_with_lease_repos().is_empty());

    // 真实运行 Fetch：只触碰选择集 a/b，outside 的远端跟踪 ref 不变。
    model.set_operation(OperationChoice::Fetch);
    model.start_run().expect("run fetch");
    assert!(model.wait_for_idle(Duration::from_secs(30)));
    let report = model.report().expect("report");
    assert_eq!(report.outcomes.len(), 2);
    assert!(
        report
            .outcomes
            .iter()
            .all(|outcome| outcome.repo != outside)
    );
    assert_eq!(
        git_ok(&repo_a, &["rev-parse", "refs/remotes/origin/main"]),
        new_remote
    );
    assert_eq!(
        git_ok(&repo_b, &["rev-parse", "refs/remotes/origin/main"]),
        new_remote
    );
    assert_eq!(
        git_ok(&outside, &["rev-parse", "refs/remotes/origin/main"]),
        outside_old,
        "fetch must not touch outside-selection repo"
    );
}

// ---------------------------------------------------------------------------
// 3) 取消运行中任务（真实慢 git 包装器）
// ---------------------------------------------------------------------------

fn write_slow_git_wrapper(dir: &Path) -> String {
    #[cfg(windows)]
    {
        let path = dir.join("slow-git.cmd");
        let content = "@echo off\r\n\
if \"%~1\"==\"--exec-path\" exit /b 1\r\n\
if \"%~3\"==\"fetch\" (\r\n\
  ping -n 4 127.0.0.1 >nul\r\n\
)\r\n\
git %*\r\n";
        fs::write(&path, content).expect("write slow git wrapper");
        path.to_string_lossy().into_owned()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("slow-git.sh");
        let content = "#!/bin/sh\n\
if [ \"$1\" = \"--exec-path\" ]; then exit 1; fi\n\
if [ \"$3\" = \"fetch\" ]; then sleep 3; fi\n\
exec git \"$@\"\n";
        fs::write(&path, content).expect("write slow git wrapper");
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod slow git wrapper");
        path.to_string_lossy().into_owned()
    }
}

#[test]
fn batch_model_cancel_running_task_terminates_in_flight_git() {
    let root = TempDir::new("cancel");
    let bare = create_bare_with_seed(&root.path);
    let repo = root.path.join("repos/cancel");
    clone_from(&bare, &repo);
    let wrapper = write_slow_git_wrapper(&root.path);

    let config = BatchUiConfig {
        git_binary: wrapper,
        max_concurrency: 2,
        event_window: Duration::from_millis(5),
        timeout: Some(Duration::from_secs(20)),
        ..BatchUiConfig::default()
    };
    let mut model = BatchUiModel::new(config).expect("model");
    model.sync_context(None, std::slice::from_ref(&repo));
    model.select_repo(&repo);
    model.set_operation(OperationChoice::Fetch);
    model.start_run().expect("start slow fetch");
    assert!(model.is_running());

    // 等 Started 事件（在途 git 已启动）。
    let wait_start = Instant::now();
    loop {
        model.poll_worker();
        if !model.started_repos().is_empty() {
            break;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(10),
            "slow fetch task never started"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(model.started_repos()[0], repo);
    assert!(model.cancel(), "cancel must be accepted while running");
    assert!(model.cancel_requested());
    assert!(!model.cancel(), "cancel is idempotent");

    let cancel_at = Instant::now();
    assert!(
        model.wait_for_idle(Duration::from_secs(10)),
        "cancelled run did not settle"
    );
    let cancel_elapsed = cancel_at.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(2500),
        "cancel should terminate in-flight git quickly (elapsed {cancel_elapsed:?})"
    );
    assert!(!model.cancel_requested());
    let report = model.report().expect("report after cancel");
    assert_eq!(report.outcomes.len(), 1);
    assert!(
        matches!(
            report.outcomes[0].status,
            batch_engine::BatchStatus::Cancelled
        ),
        "expected Cancelled, got {:?}",
        report.outcomes[0].status
    );
    // 取消后不再运行，且日志保留原因。
    assert_eq!(model.result_display_rows()[0].result, "cancelled");
}

// ---------------------------------------------------------------------------
// 4) 事件限频（≤30 次/秒）
// ---------------------------------------------------------------------------

#[test]
fn batch_model_event_stream_throttled_to_max_30_callbacks_per_second() {
    let root = TempDir::new("throttle");
    let mut repos = Vec::new();
    for ix in 0..40 {
        let repo = root.path.join(format!("repos/repo-{ix:02}"));
        init_repo(&repo);
        commit_file(&repo, "file.txt", "content\n", "init");
        repos.push(repo);
    }
    let config = BatchUiConfig {
        max_concurrency: 6,
        // 1ms 窗口刻意压测回调频率；batch-engine 的滚动 1 秒预算守卫必须
        // 把回调压在 ≤30 次/秒，且不丢事件。
        event_window: Duration::from_millis(1),
        ..BatchUiConfig::default()
    };
    let mut model = BatchUiModel::new(config).expect("model");
    model.sync_context(None, &repos);
    model.select_all_available();
    model.set_operation(OperationChoice::Status);
    model.dry_run_now();
    model.start_run().expect("status run");
    assert!(model.wait_for_idle(Duration::from_secs(60)));

    let report = model.report().expect("report");
    assert_eq!(report.outcomes.len(), 40);
    assert!(report.outcomes.iter().all(|outcome| outcome.is_success()));
    // RunStarted + 40×(Prechecked+Started+Finished) + RunFinished = 122 events。
    assert_eq!(model.events_applied(), 1 + 40 * 3 + 1);
    let callbacks = model.event_callback_count();
    assert!(callbacks >= 1, "expected callbacks");
    assert!(
        callbacks < model.events_applied(),
        "events should be coalesced into batches (callbacks={callbacks}, events={})",
        model.events_applied()
    );
    assert!(
        model.max_callbacks_in_rolling_second() <= BATCH_EVENT_CALLBACKS_PER_SECOND,
        "throttle violated: max {} callbacks in rolling 1s (total callbacks={callbacks})",
        model.max_callbacks_in_rolling_second()
    );
    let times = model.event_callback_times();
    for (index, stamp) in times.iter().enumerate() {
        let in_window = times[..=index]
            .iter()
            .filter(|other| stamp.duration_since(**other) < Duration::from_secs(1))
            .count();
        assert!(
            in_window <= BATCH_EVENT_CALLBACKS_PER_SECOND,
            "rolling window {in_window} > 30 at callback {index}"
        );
    }
}

// ---------------------------------------------------------------------------
// 5) Quick Sync Conflict / PopConflict 真实冲突 + 冲突提示
// ---------------------------------------------------------------------------

#[test]
fn batch_model_quick_sync_conflict_and_pop_conflict_notices() {
    let root = TempDir::new("sync-conflict");
    let bare = create_bare_with_seed(&root.path);
    let conflict_repo = root.path.join("repos/conflict");
    let pop_repo = root.path.join("repos/pop-conflict");
    let peer = root.path.join("repos/peer");
    for repo in [&conflict_repo, &pop_repo, &peer] {
        clone_from(&bare, repo);
    }
    // 远端由 peer 推进：与本地修改同一行冲突。
    commit_file(&peer, "base.txt", "value = remote\n", "remote change");
    git_ok(&peer, &["push", "origin", "main"]);

    // conflict_repo：本地提交改同一行（rebase 冲突）。
    commit_file(
        &conflict_repo,
        "base.txt",
        "value = local commit\n",
        "local conflict",
    );
    // pop_repo：本地未提交修改同一行（stash pop 冲突）。
    write_file(&pop_repo, "base.txt", "value = local dirty\n");

    let mut model = BatchUiModel::new(BatchUiConfig {
        max_concurrency: 2,
        event_window: Duration::from_millis(5),
        ..BatchUiConfig::default()
    })
    .expect("model");
    model.sync_context(None, &[conflict_repo.clone(), pop_repo.clone()]);
    assert!(model.select_repo(&conflict_repo));
    assert!(model.select_repo(&pop_repo));
    model.set_operation(OperationChoice::Sync);
    model.set_dirty_policy(&pop_repo, DirtyPolicy::AutoStash);
    let dry = model.dry_run_now();
    let conflict_row = dry
        .rows
        .iter()
        .find(|row| row.repo == conflict_repo)
        .unwrap();
    assert!(
        matches!(conflict_row.decision, batch_engine::PrecheckDecision::Run),
        "clean repo should run: {:?}",
        conflict_row.decision
    );
    let pop_row = dry.rows.iter().find(|row| row.repo == pop_repo).unwrap();
    assert!(
        matches!(
            pop_row.decision,
            batch_engine::PrecheckDecision::RunWithAutoStash { .. }
        ),
        "dirty AutoStash repo should run with autostash: {:?}",
        pop_row.decision
    );

    model.start_run().expect("sync run");
    assert!(
        model.wait_for_idle(Duration::from_secs(40)),
        "sync run did not finish"
    );
    let report = model.report().expect("report");
    assert_eq!(report.outcomes.len(), 2);
    let conflict_outcome = report
        .outcomes
        .iter()
        .find(|outcome| outcome.repo == conflict_repo)
        .unwrap();
    let sync = conflict_outcome.sync.as_ref().expect("sync outcome");
    assert_eq!(sync.classification, SyncClassification::Conflict);
    assert!(
        matches!(sync.state, SyncState::Conflict { .. }),
        "expected rebase conflict state, got {:?}",
        sync.state
    );
    assert_eq!(conflict_kind(conflict_outcome), Some("conflict"));
    assert_eq!(conflict_outcome.status.label(), "failed");

    let pop_outcome = report
        .outcomes
        .iter()
        .find(|outcome| outcome.repo == pop_repo)
        .unwrap();
    let sync = pop_outcome.sync.as_ref().expect("sync outcome");
    assert_eq!(sync.classification, SyncClassification::Conflict);
    assert!(
        matches!(sync.state, SyncState::PopConflict { .. }),
        "expected stash pop conflict state, got {:?}",
        sync.state
    );
    assert_eq!(conflict_kind(pop_outcome), Some("pop_conflict"));

    let notices = model.conflict_notices();
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().any(|notice| notice.kind == "conflict"));
    assert!(notices.iter().any(|notice| notice.kind == "pop_conflict"));
    let rows = model.result_display_rows();
    assert!(rows.iter().all(|row| row.is_conflict));
    assert!(rows.iter().all(|row| row.result == "conflict"));
    // 结果表行可展开日志（Quick Sync 日志含冲突 info）。
    model.toggle_log(&conflict_repo);
    let logs = model.expanded_logs();
    assert_eq!(logs.len(), 1);
    assert!(
        !logs[0].1.is_empty(),
        "Quick Sync conflict log should not be empty"
    );
}

// ---------------------------------------------------------------------------
// 6) GPUI 面板 + Workspace 扫描 + 真实点击全链路
// ---------------------------------------------------------------------------

mod gpui_support {
    use super::*;
    use gpui_kit::{AnyWindowHandle, ElementId, SharedString, TestAppContext, VisualTestContext};
    use workspace_scan::ScanConfig;

    pub fn init_app(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let _ = gpui_kit::base::Theme::global_mut(cx);
            cx.bind_keys(ui_workbench::tab_action_bindings());
            cx.bind_keys(ui_workbench::preferences_key_bindings());
            ui_workbench::register_workbench_panels(cx);
        });
    }

    pub fn wait_hub_repos(hub: &std::sync::Arc<WorkspaceHub>, expected: usize, timeout: Duration) {
        let start = Instant::now();
        loop {
            let snapshot = hub.snapshot();
            if snapshot.repos.len() >= expected && !snapshot.scanning {
                return;
            }
            assert!(
                start.elapsed() < timeout,
                "hub scan timeout: expected {expected} repos, got {}",
                snapshot.repos.len()
            );
            hub.start();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn hub_for(root: &Path, state_dir: &Path) -> std::sync::Arc<WorkspaceHub> {
        let hub = WorkspaceHub::with_config(
            state_dir,
            WorkspaceHubConfig {
                scan_config: ScanConfig::default(),
                status_enabled: false,
                watch_enabled: false,
                ..WorkspaceHubConfig::default()
            },
        );
        hub.start();
        assert!(hub.add_root(root).expect("add workspace root"));
        hub
    }

    pub fn drive_panel(panel: &gpui_kit::Entity<BatchPanel>, cx: &mut VisualTestContext) -> bool {
        cx.update_window_entity(panel, |panel, _window, cx| {
            panel.poll_background(cx);
        });
        cx.read(|cx| panel.read(cx).batch_view().model().is_busy())
    }

    pub fn wait_model(
        panel: &gpui_kit::Entity<BatchPanel>,
        cx: &mut VisualTestContext,
        what: &str,
        timeout: Duration,
        mut pred: impl FnMut(&BatchUiModel) -> bool,
    ) {
        let start = Instant::now();
        loop {
            drive_panel(panel, cx);
            if cx.read(|cx| pred(panel.read(cx).batch_view().model())) {
                return;
            }
            assert!(
                start.elapsed() < timeout,
                "等待超时：{what}（phase={:?}）",
                cx.read(|cx| panel.read(cx).batch_view().model().phase())
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn render_frame(cx: &mut VisualTestContext, handle: AnyWindowHandle) {
        cx.update_window(handle, |_view, window, cx| window.render_frame(cx))
            .expect("render frame");
    }

    pub fn click(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
        render_frame(cx, handle);
        cx.update_window(handle, |_view, window, cx| {
            window.click(ElementId::Name(SharedString::from(id.to_string())), cx);
        })
        .unwrap_or_else(|_| panic!("click {id}"));
    }

    pub fn assert_visible(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) {
        render_frame(cx, handle);
        cx.update_window(handle, |_view, window, _cx| {
            let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
            assert!(snapshot.visible(), "{id} 应可见");
        })
        .unwrap_or_else(|_| panic!("find {id}"));
    }

    pub fn element_label(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> String {
        render_frame(cx, handle);
        cx.update_window(handle, |_view, window, _cx| {
            let snapshot = window.find(ElementId::Name(SharedString::from(id.to_string())));
            snapshot.label().unwrap_or_default().to_string()
        })
        .unwrap_or_else(|_| panic!("label of {id}"))
    }

    pub fn element_exists(cx: &mut VisualTestContext, handle: AnyWindowHandle, id: &str) -> bool {
        render_frame(cx, handle);
        cx.update_window(handle, |_view, window, _cx| {
            window
                .try_find(ElementId::Name(SharedString::from(id.to_string())))
                .is_some()
        })
        .expect("try_find")
    }
}

#[gpui_kit::test]
fn batch_panel_gpui_full_chain_from_workspace_scan(cx: &mut TestAppContext) {
    gpui_support::init_app(cx);
    let root = TempDir::new("gpui-chain");
    let bare = create_bare_with_seed(&root.path);
    let workspace_root = root.path.join("workspace");
    let workspace_state = root.path.join("state");
    fs::create_dir_all(&workspace_root).expect("mkdir workspace root");

    let clean = workspace_root.join("clean");
    let dirty = workspace_root.join("dirty");
    let detached = workspace_root.join("detached");
    let in_progress = workspace_root.join("in-progress");
    let no_upstream = workspace_root.join("no-upstream");
    let broken = workspace_root.join("broken");
    for repo in [&clean, &dirty, &detached, &in_progress, &broken] {
        clone_from(&bare, repo);
    }
    write_file(&dirty, "dirty.txt", "dirty\n");
    git_ok(&detached, &["checkout", "--detach", "HEAD"]);
    fs::create_dir_all(in_progress.join(".git/rebase-merge")).expect("mkdir rebase-merge");
    init_repo(&no_upstream);
    commit_file(&no_upstream, "local.txt", "local\n", "local");
    git_ok(
        &broken,
        &[
            "remote",
            "set-url",
            "origin",
            root.path.join("missing.git").to_str().unwrap(),
        ],
    );

    let hub = gpui_support::hub_for(&workspace_root, &workspace_state);
    cx.update(|cx| install_workspace_hub(cx, hub.clone()));
    gpui_support::wait_hub_repos(&hub, 6, Duration::from_secs(30));

    let mut handle_out = None;
    let (panel, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        BatchPanel::with_hub_and_active(Some(hub.clone()), None, None, window, cx)
    });
    let handle = handle_out.expect("window handle");

    // 扫描结果进入可用仓库列表（来自 #87 WorkspaceHub），初始不自动勾选。
    gpui_support::wait_model(
        &panel,
        cx,
        "workspace repos loaded",
        Duration::from_secs(20),
        |model| model.available_count() == 6,
    );
    let available = cx.read(|cx| {
        panel
            .read(cx)
            .batch_view()
            .model()
            .available_repos()
            .to_vec()
    });
    let index_of = |path: &Path| {
        available
            .iter()
            .position(|repo| repo == path)
            .unwrap_or_else(|| panic!("repo {} not found in scan", path.display()))
    };
    assert!(cx.read(|cx| {
        panel
            .read(cx)
            .batch_view()
            .model()
            .selected_repos()
            .is_empty()
    }));

    // 三不提示可见。
    gpui_support::assert_visible(cx, handle, "batch-panel");
    gpui_support::assert_visible(cx, handle, "batch-three-no");
    let three_no = gpui_support::element_label(cx, handle, "batch-three-no");
    assert!(three_no.contains("不删除"), "{three_no}");
    assert!(three_no.contains("force-push"), "{three_no}");
    assert!(three_no.contains("选择集之外"), "{three_no}");

    // 通过真实点击勾选：dirty / detached / in-progress / no-upstream。
    for repo in [&dirty, &detached, &in_progress, &no_upstream] {
        let id = format!("batch-repo-toggle-{}", index_of(repo));
        gpui_support::click(cx, handle, &id);
        cx.run_until_parked();
    }
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        assert_eq!(model.selected_repos().len(), 4);
        assert!(model.selected_repos().contains(&dirty));
        assert!(!model.selected_repos().contains(&clean));
    });

    // Operation 选择：Pull (rebase)。
    gpui_support::click(cx, handle, "batch-op-pull-rebase");
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).batch_view().model().operation(),
            OperationChoice::PullRebase
        );
    });
    // dry-run 预检表（真实后台线程 + 预检分类器）。
    gpui_support::click(cx, handle, "batch-dry-run");
    gpui_support::wait_model(
        &panel,
        cx,
        "dry-run finished",
        Duration::from_secs(20),
        |model| !model.is_busy() && model.dry_run().is_some(),
    );
    gpui_support::assert_visible(cx, handle, "batch-precheck-table");
    gpui_support::assert_visible(cx, handle, "batch-dry-run-commands");
    let commands_text = gpui_support::element_label(cx, handle, "batch-dry-run-commands");
    assert!(
        commands_text.contains("precheck skipped") || commands_text.contains("Skip"),
        "commands pane label: {commands_text}"
    );
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        let rows = model.precheck_display_rows();
        assert_eq!(rows.len(), 4);
        let row_for = |repo: &Path| rows.iter().find(|row| row.repo == repo).unwrap();
        assert_eq!(row_for(&dirty).decision, "Skip");
        assert_eq!(row_for(&detached).decision, "Skip");
        assert_eq!(row_for(&in_progress).decision, "Skip");
        assert_eq!(row_for(&no_upstream).decision, "Skip");
        assert!(
            row_for(&dirty)
                .issues
                .iter()
                .any(|i| i.starts_with("dirty:"))
        );
        assert!(
            row_for(&detached)
                .issues
                .iter()
                .any(|i| i.starts_with("detached_head:"))
        );
        assert!(
            row_for(&in_progress)
                .issues
                .iter()
                .any(|i| i.starts_with("in_progress:"))
        );
        assert!(
            row_for(&no_upstream)
                .issues
                .iter()
                .any(|i| i.starts_with("no_upstream:"))
        );
    });

    // 逐仓改策略：点击 dirty 策略 chip Skip → AutoStash，dry-run 即时更新。
    let rows = cx.read(|cx| panel.read(cx).batch_view().model().precheck_display_rows());
    let dirty_row_ix = rows
        .iter()
        .position(|row| row.repo == dirty)
        .expect("dirty row index");
    let dirty_policy_id = format!("batch-dirty-policy-{dirty_row_ix}");
    gpui_support::click(cx, handle, &dirty_policy_id);
    cx.run_until_parked();
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        let rows = model.precheck_display_rows();
        let dirty_row = rows.iter().find(|row| row.repo == dirty).unwrap();
        assert_eq!(dirty_row.decision, "RunWithAutoStash");
        assert_eq!(dirty_row.dirty_policy, DirtyPolicy::AutoStash);
        let commands = model
            .dry_run()
            .unwrap()
            .rows
            .iter()
            .find(|r| r.repo == dirty)
            .unwrap();
        let commands = commands
            .commands
            .iter()
            .map(|c| c.shell_display())
            .collect::<Vec<_>>();
        assert_eq!(
            commands,
            vec![
                "git stash push --include-untracked --message bosk-batch-autostash",
                "git pull --progress --no-edit --rebase origin",
                "git stash pop",
            ]
        );
    });
    // 再点一次 → Fail。
    gpui_support::click(cx, handle, &dirty_policy_id);
    cx.run_until_parked();
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        assert_eq!(
            model
                .precheck_display_rows()
                .iter()
                .find(|row| row.repo == dirty)
                .unwrap()
                .decision,
            "Fail"
        );
    });

    // Push 模式：逐仓 force-with-lease 开关默认关；点击显式开启只影响该仓。
    gpui_support::click(cx, handle, "batch-op-push");
    cx.run_until_parked();
    gpui_support::assert_visible(cx, handle, "batch-force-0");
    let force_label = gpui_support::element_label(cx, handle, "batch-force-0");
    assert!(
        force_label.contains("关"),
        "force default off: {force_label}"
    );
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        assert!(model.force_with_lease_repos().is_empty());
        assert!(model.precheck_display_rows().iter().all(|row| {
            row.commands
                .iter()
                .all(|command| !command.contains("--force"))
        }));
    });
    gpui_support::click(cx, handle, "batch-force-0");
    cx.run_until_parked();
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        assert_eq!(model.selected_repos().len(), 4);
        assert_eq!(model.force_with_lease_repos().len(), 1);
        assert_eq!(model.force_with_lease_repos()[0], model.selected_repos()[0]);
    });
    gpui_support::click(cx, handle, "batch-force-0");
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(
            panel
                .read(cx)
                .batch_view()
                .model()
                .force_with_lease_repos()
                .is_empty()
        );
    });

    // 清空选择，改选 clean + broken，Fetch → dry-run → 运行。
    gpui_support::click(cx, handle, "batch-clear-selection");
    cx.run_until_parked();
    for repo in [&clean, &broken] {
        let id = format!("batch-repo-toggle-{}", index_of(repo));
        gpui_support::click(cx, handle, &id);
        cx.run_until_parked();
    }
    gpui_support::click(cx, handle, "batch-op-fetch");
    cx.run_until_parked();
    gpui_support::click(cx, handle, "batch-dry-run");
    gpui_support::wait_model(
        &panel,
        cx,
        "fetch dry-run finished",
        Duration::from_secs(20),
        |model| !model.is_busy() && model.dry_run().is_some(),
    );
    gpui_support::click(cx, handle, "batch-run");
    gpui_support::wait_model(
        &panel,
        cx,
        "fetch run finished",
        Duration::from_secs(40),
        |model| !model.is_busy() && model.report().is_some(),
    );
    gpui_support::assert_visible(cx, handle, "batch-results-table");
    cx.read(|cx| {
        let model = panel.read(cx).batch_view().model();
        let report = model.report().expect("report");
        assert_eq!(report.outcomes.len(), 2);
        assert_eq!(report.outcomes[0].repo, clean);
        assert!(report.outcomes[0].is_success());
        assert_eq!(report.outcomes[1].repo, broken);
        assert!(report.outcomes[1].is_failed());
        assert!(model.conflict_notices().is_empty());
        assert!(model.max_callbacks_in_rolling_second() <= BATCH_EVENT_CALLBACKS_PER_SECOND);
    });

    // 展开日志（真实点击结果表 DataTable 的日志列按钮）。
    assert!(gpui_support::element_exists(
        cx,
        handle,
        "batch-log-toggle-0"
    ));
    gpui_support::click(cx, handle, "batch-log-toggle-0");
    cx.run_until_parked();
    gpui_support::assert_visible(cx, handle, "batch-log-panel");
    let log_label = gpui_support::element_label(cx, handle, "batch-log-panel");
    assert!(
        log_label.contains("$ git fetch --progress origin"),
        "expanded log label: {log_label}"
    );
    cx.read(|cx| {
        assert!(panel.read(cx).batch_view().model().is_log_expanded(&clean));
    });

    // 修复 broken remote 后点击重试失败项 → 只重试失败项并成功。
    git_ok(
        &broken,
        &["remote", "set-url", "origin", bare.to_str().unwrap()],
    );
    assert!(gpui_support::element_exists(
        cx,
        handle,
        "batch-retry-failed"
    ));
    gpui_support::click(cx, handle, "batch-retry-failed");
    gpui_support::wait_model(
        &panel,
        cx,
        "retry finished",
        Duration::from_secs(40),
        |model| {
            !model.is_busy()
                && model.report().is_some_and(|report| {
                    report.outcomes.len() == 1 && report.outcomes[0].is_success()
                })
        },
    );

    // 点击导出 CSV → 写入默认路径，内容与 report.to_csv 一致。
    let csv_path = cx.read(|cx| panel.read(cx).batch_view().model().csv_path().to_path_buf());
    let _ = fs::remove_file(&csv_path);
    gpui_support::click(cx, handle, "batch-export-csv");
    cx.run_until_parked();
    let csv = fs::read_to_string(&csv_path).expect("csv written by export button");
    cx.read(|cx| {
        let report = panel.read(cx).batch_view().model().report().unwrap();
        assert_eq!(csv, report.to_csv());
        assert!(csv.contains("broken"));
        assert!(csv.contains(",Fetch,success,"));
    });
    let _ = fs::remove_file(&csv_path);
}

// ---------------------------------------------------------------------------
// 7) 多标签：批量面板跟随活动仓库上下文；Quick Sync 冲突可打开冲突面板
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn batch_panel_multitab_context_and_quick_sync_conflict_opens_conflict_panel(
    cx: &mut TestAppContext,
) {
    gpui_support::init_app(cx);
    let root = TempDir::new("gpui-multitab");
    let bare = create_bare_with_seed(&root.path);
    let conflict_repo = root.path.join("repos/conflict-tab");
    let clean_repo = root.path.join("repos/clean-tab");
    let peer = root.path.join("repos/peer");
    for repo in [&conflict_repo, &clean_repo, &peer] {
        clone_from(&bare, repo);
    }
    commit_file(&peer, "base.txt", "value = remote\n", "remote change");
    git_ok(&peer, &["push", "origin", "main"]);
    commit_file(
        &conflict_repo,
        "base.txt",
        "value = local\n",
        "local change",
    );

    let state_root = root.path.join("state");
    let layout_state = state_root.join("layout");
    let settings_state = state_root.join("settings");
    cx.update(|cx| {
        cx.set_global(ui_workbench::SettingsGlobal {
            store: ui_workbench::SettingsStore::new(&settings_state, None),
        });
    });
    let mut handle_out = None;
    let (view, cx) = cx.add_window_view(|window, cx| {
        handle_out = Some(window.window_handle());
        ui_workbench::WorkbenchView::new(
            ui_workbench::LayoutStore::new(layout_state),
            vec![conflict_repo.clone(), clean_repo.clone()],
            None,
            window,
            cx,
        )
    });
    let handle = handle_out.expect("window handle");

    // 两个标签的默认布局 bottom dock 都含 BatchPanel；面板按活动标签仓库预选。
    let panel_a = cx.update(|_window, cx| {
        let area_id = view.read(cx).tab_area(0).expect("tab a area").entity_id();
        BatchPanelRegistry::entity(cx, area_id).expect("tab A batch panel")
    });
    let panel_b = cx.update(|_window, cx| {
        let area_id = view.read(cx).tab_area(1).expect("tab b area").entity_id();
        BatchPanelRegistry::entity(cx, area_id).expect("tab B batch panel")
    });
    // 手动泵同步上下文（不依赖默认 120ms 定时器）。
    for _ in 0..5 {
        gpui_support::drive_panel(&panel_a, cx);
        gpui_support::drive_panel(&panel_b, cx);
    }
    cx.read(|cx| {
        let model_a = panel_a.read(cx).batch_view().model();
        assert_eq!(model_a.active_repo(), Some(conflict_repo.as_path()));
        assert!(
            model_a.is_selected(&conflict_repo),
            "active repo preselected in tab A"
        );
        let model_b = panel_b.read(cx).batch_view().model();
        assert_eq!(model_b.active_repo(), Some(clean_repo.as_path()));
        assert!(
            model_b.is_selected(&clean_repo),
            "active repo preselected in tab B"
        );
    });

    // 在 tab A 的批量面板设置 Sync 并运行（真实 rebase 冲突）。
    cx.update_window_entity(&panel_a, |panel, _window, _cx| {
        let model = panel.batch_view_mut().model_mut();
        model.set_operation(OperationChoice::Sync);
        model.start_run().expect("start sync");
    });
    gpui_support::wait_model(
        &panel_a,
        cx,
        "tab A sync conflict",
        Duration::from_secs(40),
        |model| !model.is_busy() && model.report().is_some(),
    );
    cx.read(|cx| {
        let model = panel_a.read(cx).batch_view().model();
        let notices = model.conflict_notices();
        assert_eq!(notices.len(), 1, "expected one sync conflict notice");
        assert_eq!(notices[0].repo, conflict_repo);
        assert_eq!(notices[0].kind, "conflict");
    });

    // 选中 tab A 底 dock 的 BatchPanel 标签，渲染并点击「打开冲突面板」。
    let area_a = cx.update(|_window, cx| view.read(cx).tab_area(0).expect("tab a area").clone());
    cx.update_window_entity(&area_a, |area, window, cx| {
        area.set_dock_size(
            gpui_kit::component::dock::DockPlacement::Bottom,
            gpui_kit::px(620.0),
            window,
            cx,
        );
        let panel_id = gpui_kit::component::dock::PanelId::from(panel_a.entity_id());
        area.select_panel(panel_id, window, cx);
    });
    cx.update_window(handle, |_view, window, cx| window.render_frame(cx))
        .expect("render frame");
    // 先同步一次让冲突提示进入视图（模型已更新；push_table_rows 已在轮询中完成）。
    cx.update_window_entity(&panel_a, |panel, _window, cx| {
        panel.poll_background(cx);
    });
    gpui_support::assert_visible(cx, handle, "batch-conflict-notice");
    let notice_label = gpui_support::element_label(cx, handle, "batch-conflict-notice");
    assert!(notice_label.contains("Quick Sync 冲突"), "{notice_label}");
    gpui_support::click(cx, handle, "batch-open-conflict");
    let bottom =
        cx.update(|_window, cx| area_a.read(cx).dump(cx).bottom_dock.expect("bottom dock"));
    assert_eq!(
        bottom.panel().info.active_index(),
        Some(3),
        "clicking conflict notice opens ConflictPanel tab"
    );
}
