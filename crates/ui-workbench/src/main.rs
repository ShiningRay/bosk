//! ui-workbench 可执行入口（issue #16）：
//! CLI（多仓库路径 + `--state-dir`）→ Workbench 窗口。
//!
//! 用法：
//! ```text
//! ui-workbench [--state-dir <dir>] [--bench [--count N] [--repo <path>]]
//!              [--diff-bench] [--sidebar-bench] [--status-bench]
//!              [--conflict-demo] [repo1 repo2 ...]
//! ```
//! - 位置参数：要打开的仓库路径（可多个，一个仓库一个标签）；
//! - `--state-dir <dir>`：布局 JSON 存放目录（默认平台应用数据目录下的
//!   `bosk/`，见 `state::default_state_dir`）；测试与临时验证用；
//! - `--bench`：issue #18 实测模式——单仓库标签 + 脚本化实测（首屏/滚动
//!   p99/跳转延迟），BENCH 行打印到 stdout；RSS 由外部 Get-Process 采样
//!   （见报告，不在进程内采）。`--count N` 覆盖加载窗口上限（默认 10 万），
//!   `--repo <path>` 覆盖基准仓库（默认 repo-1m）。报告打印后 2.5s 自动关窗。
//! - `--diff-bench`：issue #19 实测模式——临时夹具仓库（普通 commit ≤2000
//!   行 diff + 50k 行 diff 大 commit）+ 脚本化实测：普通 commit 切换
//!   ≤80ms、缓存命中 ≤16ms、50k 首屏骨架 ≤150ms + 脚本化滚动帧耗时。
//!   DIFFBENCH 行打印到 stdout；测量方法见 diff_view 模块文档（选择时刻
//!   Instant 锚点 → 载荷应用 → on_next_frame 首帧；滚动为逐帧
//!   scroll_to_line 连续脚本，帧间隔取差值）。
//! - `--sidebar-bench`：issue #17 大数据量实测模式——临时夹具仓库
//!   （5,000 refs：2,500 本地分支 + 1,500 远程分支/3 remote + 1,000 标签 +
//!   annotated tag），脚本化展开全部分组 → 虚拟 Tree 滚动采帧 → 过滤/清空
//!   计时；SIDEBARBENCH 行打印到 stdout，报告后 2.5s 自动关窗。
//! - `--status-bench`：issue #20 实测模式——默认打开 `dirty-50k` 夹具
//!   （`--repo <path>` 覆盖），Status 面板后台扫描加载 → 虚拟列表脚本化
//!   滚动采帧 → 打印 STATUSBENCH（条目/分组计数、加载耗时、滚动 p50/p99），
//!   报告后保留窗口 8s 供外部截图。
//! - `--conflict-demo`：issue #94 真机演示/截图模式——临时真实 git 仓库
//!   构造 rebase 冲突（两个冲突文件），默认布局选中底 dock 的冲突面板并
//!   展开底 dock，窗口保持打开供人工操作/外部截图（不修改任何真实仓库）。
//! - `--columns-demo`：issue #50 真机演示/截图模式——构造 6 个真实 git
//!   夹具仓库并直接进入分列视图（每仓库一列，首列焦点加载提交列表 + Diff，
//!   其余列仅轻量状态行），窗口保持打开供人工操作/外部截图。
//! - `--batch-demo`：issue #89 真机演示/截图模式——构造 4 个真实 git 夹具
//!   仓库（clean / dirty / no-upstream / broken-remote，本地 bare 远端），
//!   默认布局展开并选中底 dock 的批量操作面板，面板自动全选 → dry-run
//!   预检 → 运行一次 Pull(rebase)（结果含 success / skipped / failed），
//!   窗口保持打开供人工操作/外部截图。
//! - `--blame-demo`：issue #117 真机演示/截图模式——构造多作者 + rename +
//!   12k 行大文件的真实 git 夹具仓库，自动打开该文件的文件历史与 Blame
//!   面板（底 dock 展开），窗口保持打开供人工操作/外部截图。
//! - `--lfs-ssh-cred-demo <scene>`：issue #126 真机演示/截图模式，scene ∈
//!   `lfs` / `lfs-prefs` / `ssh` / `ssh-unavailable` / `gpg-missing` /
//!   `gpg-available` / `accounts`。
//!   构造真实 git LFS 夹具仓库（缺失 git-lfs 用脚本 shim + PATH 隔离注入）、真实
//!   `ssh-keygen` 密钥 + fake agent 脚本、多账号 MemoryTokenStore + 真实
//!   `github-accounts.json`；可选自动打开对应 Preferences 分组，窗口保持打开供外部截图。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use git_engine::Oid;
use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, point, px,
    size,
};
use ui_workbench::{
    BatchDemoRun, BenchRun, BlameDemoRun, COMMIT_GRAPH_WINDOW, ColumnsDemoRun, ConflictDemoRun,
    DiffBenchRun, LayoutStore, RepoListAutoFocus, SettingsGlobal, SettingsStore, SidebarBenchRun,
    StatusBenchRun, WINDOW_TITLE, WorkbenchView, WorkspaceHub, default_state_dir,
    install_workspace_hub, preferences_key_bindings, register_workbench_panels,
    tab_action_bindings,
};

/// bench 默认基准仓库（issue #18：repo-1m 合成基准仓，1,000,000 commits）。
const BENCH_DEFAULT_REPO: &str = r"C:\Users\ShiningRay\bench-fixtures\repo-1m";
/// status bench 默认夹具（issue #20：dirty-50k 脏工作区）。
const STATUS_BENCH_DEFAULT_REPO: &str = r"C:\Users\ShiningRay\bench-fixtures\dirty-50k";

struct Cli {
    repos: Vec<PathBuf>,
    state_dir: Option<PathBuf>,
    bench: bool,
    bench_count: usize,
    bench_repo: Option<PathBuf>,
    diff_bench: bool,
    sidebar_bench: bool,
    status_bench: bool,
    conflict_demo: bool,
    ai_conflict_demo: Option<String>,
    ai_commit_demo: Option<String>,
    columns_demo: bool,
    batch_demo: bool,
    blame_demo: bool,
    lfs_ssh_cred_demo: Option<String>,
    workspace_roots: Vec<PathBuf>,
}

const AI_DEMO_SCENES: [&str; 6] = [
    "consent",
    "suggestions",
    "trivial",
    "prefs",
    "prefs-key",
    "unconfigured",
];

fn parse_cli() -> Cli {
    let mut cli = Cli {
        repos: Vec::new(),
        state_dir: None,
        bench: false,
        bench_count: COMMIT_GRAPH_WINDOW,
        bench_repo: None,
        diff_bench: false,
        sidebar_bench: false,
        status_bench: false,
        conflict_demo: false,
        ai_conflict_demo: None,
        ai_commit_demo: None,
        columns_demo: false,
        batch_demo: false,
        blame_demo: false,
        lfs_ssh_cred_demo: None,
        workspace_roots: Vec::new(),
    };
    let mut it = std::env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--state-dir" => {
                if let Some(dir) = it.next() {
                    cli.state_dir = Some(PathBuf::from(dir));
                }
            }
            "--bench" => cli.bench = true,
            "--count" => {
                if let Some(v) = it.next() {
                    cli.bench_count = v.parse().expect("--count N");
                }
            }
            "--repo" => {
                if let Some(v) = it.next() {
                    cli.bench_repo = Some(PathBuf::from(v));
                }
            }
            "--diff-bench" => cli.diff_bench = true,
            "--sidebar-bench" => cli.sidebar_bench = true,
            "--status-bench" => cli.status_bench = true,
            "--conflict-demo" => cli.conflict_demo = true,
            "--ai-conflict-demo" => {
                let scene = match it.peek() {
                    Some(next) if AI_DEMO_SCENES.contains(&next.as_str()) => {
                        it.next().unwrap_or_else(|| "consent".to_string())
                    }
                    _ => "consent".to_string(),
                };
                cli.ai_conflict_demo = Some(scene);
            }
            "--ai-commit-msg-demo" => {
                const COMMIT_DEMO_SCENES: [&str; 7] = [
                    "consent",
                    "draft",
                    "variant",
                    "stale",
                    "fallback",
                    "prefs",
                    "unconfigured",
                ];
                let scene = match it.peek() {
                    Some(next) if COMMIT_DEMO_SCENES.contains(&next.as_str()) => {
                        it.next().unwrap_or_else(|| "consent".to_string())
                    }
                    _ => "consent".to_string(),
                };
                cli.ai_commit_demo = Some(scene);
            }
            "--columns-demo" => cli.columns_demo = true,
            "--batch-demo" => cli.batch_demo = true,
            "--blame-demo" => cli.blame_demo = true,
            "--lfs-ssh-cred-demo" => {
                const SCENES: [&str; 7] = [
                    "lfs",
                    "lfs-prefs",
                    "ssh",
                    "ssh-unavailable",
                    "gpg-missing",
                    "gpg-available",
                    "accounts",
                ];
                let scene = match it.peek() {
                    Some(next) if SCENES.contains(&next.as_str()) => {
                        it.next().unwrap_or_else(|| "lfs".to_string())
                    }
                    _ => "lfs".to_string(),
                };
                cli.lfs_ssh_cred_demo = Some(scene);
            }
            "--workspace-root" => {
                if let Some(dir) = it.next() {
                    cli.workspace_roots.push(PathBuf::from(dir));
                }
            }
            other => cli.repos.push(PathBuf::from(other)),
        }
    }
    cli
}

/// 构造 `--blame-demo` 夹具仓库：多作者 + 12k 行大文件 + 纯 rename + rename
/// 后修改；返回 `(repo, 目标文件相对路径)`。
fn build_blame_demo_fixture() -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("bosk-blame-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create blame demo dir");
    let git = |args: &[&str], author: &str, email: &str, date: &str| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", author)
            .env("GIT_AUTHOR_EMAIL", email)
            .env("GIT_COMMITTER_NAME", author)
            .env("GIT_COMMITTER_EMAIL", email)
            .env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date)
            .output()
            .expect("spawn git in blame demo fixture");
        assert!(
            out.status.success(),
            "blame demo git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(
        &["init", "-q", "-b", "main"],
        "Bosk Demo",
        "demo@bosk.local",
        "2023-11-14T22:13:20Z",
    );
    git(
        &["config", "user.email", "demo@bosk.local"],
        "Bosk Demo",
        "demo@bosk.local",
        "2023-11-14T22:13:20Z",
    );
    git(
        &["config", "user.name", "Bosk Demo"],
        "Bosk Demo",
        "demo@bosk.local",
        "2023-11-14T22:13:20Z",
    );
    git(
        &["config", "core.autocrlf", "false"],
        "Bosk Demo",
        "demo@bosk.local",
        "2023-11-14T22:13:20Z",
    );
    git(
        &["config", "commit.gpgsign", "false"],
        "Bosk Demo",
        "demo@bosk.local",
        "2023-11-14T22:13:20Z",
    );
    let lines: Vec<String> = (1..=12_000)
        .map(|i| format!("// line {i:05}: Bosk blame demo content for virtual scrolling"))
        .collect();
    std::fs::write(dir.join("src/demo.rs"), lines.join("\n") + "\n").expect("write demo base");
    git(
        &["add", "."],
        "Alice",
        "alice@bosk.local",
        "2023-11-14T22:15:00Z",
    );
    git(
        &["commit", "-m", "base commit (12k-line demo file)", "-q"],
        "Alice",
        "alice@bosk.local",
        "2023-11-14T22:15:00Z",
    );
    let mut edited = lines.clone();
    for i in [99usize, 100, 101, 5_000, 5_001] {
        edited[i] = format!("// line {:05}: Bob edit", i + 1);
    }
    std::fs::write(dir.join("src/demo.rs"), edited.join("\n") + "\n").expect("write bob edits");
    git(
        &["add", "."],
        "Bob",
        "bob@bosk.local",
        "2023-11-14T22:20:00Z",
    );
    git(
        &["commit", "-m", "bob edits a few lines", "-q"],
        "Bob",
        "bob@bosk.local",
        "2023-11-14T22:20:00Z",
    );
    git(
        &["mv", "src/demo.rs", "src/renamed_demo.rs"],
        "Carol",
        "carol@bosk.local",
        "2023-11-14T22:25:00Z",
    );
    git(
        &["commit", "-m", "rename demo file", "-q"],
        "Carol",
        "carol@bosk.local",
        "2023-11-14T22:25:00Z",
    );
    for (i, line) in edited.iter_mut().enumerate().skip(11_990) {
        *line = format!("// line {:05}: Dave edit", i + 1);
    }
    std::fs::write(dir.join("src/renamed_demo.rs"), edited.join("\n") + "\n")
        .expect("write dave edits");
    git(
        &["add", "."],
        "Dave",
        "dave@bosk.local",
        "2023-11-14T22:30:00Z",
    );
    git(
        &["commit", "-m", "dave edits tail lines", "-q"],
        "Dave",
        "dave@bosk.local",
        "2023-11-14T22:30:00Z",
    );
    println!(
        "BLAMEDEMO fixture ready repo={} path=src/renamed_demo.rs lines=12000",
        dir.display()
    );
    (dir, "src/renamed_demo.rs".to_string())
}

// ---------------------------------------------------------------------------
// --conflict-demo 夹具仓库（issue #94：真实 rebase 冲突，两个冲突文件）
// ---------------------------------------------------------------------------

/// 构造一个真实 rebase 冲突仓库：`main` 与 `feature` 对同一文件的同两处做
/// 了不同修改；`git rebase main` 停在冲突（rebase-merge 状态）。返回仓库路径。
fn build_conflict_demo_fixture() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bosk-conflict-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create conflict demo repo dir");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .output()
            .expect("spawn git in conflict demo fixture")
    };
    let git_ok = |args: &[&str]| {
        let out = git(args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&["init", "-b", "main"]);
    git_ok(&["config", "user.email", "demo@bosk.local"]);
    git_ok(&["config", "user.name", "Bosk Conflict Demo"]);
    git_ok(&["config", "core.autocrlf", "false"]);
    git_ok(&["config", "commit.gpgsign", "false"]);
    let story_base = "header\nvalue = base\nfooter\n";
    let notes_base = "title\n\n- base note\n";
    std::fs::write(dir.join("story.txt"), story_base).expect("write story base");
    std::fs::write(dir.join("notes.txt"), notes_base).expect("write notes base");
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "base commit", "-q"]);
    git_ok(&["switch", "-c", "feature"]);
    std::fs::write(dir.join("story.txt"), "header\nvalue = feature\nfooter\n")
        .expect("write story feature");
    std::fs::write(dir.join("notes.txt"), "title\n\n- feature note\n")
        .expect("write notes feature");
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "feature change", "-q"]);
    git_ok(&["switch", "main"]);
    std::fs::write(dir.join("story.txt"), "header\nvalue = main\nfooter\n")
        .expect("write story main");
    std::fs::write(dir.join("notes.txt"), "title\n\n- main note\n").expect("write notes main");
    git_ok(&["add", "."]);
    git_ok(&["commit", "-m", "main change", "-q"]);
    git_ok(&["switch", "feature"]);
    let rebase = git(&["rebase", "main"]);
    assert!(
        !rebase.status.success(),
        "expected rebase conflict in demo fixture"
    );
    println!(
        "CONFLICTDEMO fixture ready repo={} (rebase conflict: story.txt, notes.txt)",
        dir.display()
    );
    dir
}

// ---------------------------------------------------------------------------
// --ai-conflict-demo 夹具（issue #133：真实 git merge 冲突 + 显式标注的 fake provider）
// ---------------------------------------------------------------------------

/// 构造含三类冲突 hunk 的真实 git merge 冲突：
/// - hunk 0：逻辑内容冲突（非平凡，交 AI 建议）；
/// - hunk 1：仅空白差异（平凡队列可启发式识别）；
/// - hunk 2：import 排序差异（平凡队列可启发式识别）。
///
/// 返回真实仓库路径（不会在任何真实仓库上执行）。
fn build_ai_conflict_demo_fixture() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bosk-ai-conflict-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create ai conflict demo dir");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .stdin(Stdio::null())
            .output()
            .expect("spawn git in ai conflict demo fixture");
        assert!(
            out.status.success() || args.first() == Some(&"merge"),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.email", "demo@bosk.local"]);
    run_git(&["config", "user.name", "Bosk AI Demo"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    run_git(&["config", "merge.conflictStyle", "merge"]);

    let base = "// Bosk AI conflict demo\n\
fn mode() -> &'static str {\n\
    \"base\"\n\
}\n\
// spacer-a1\n// spacer-a2\n// spacer-a3\n// spacer-a4\n// spacer-a5\n// spacer-a6\n\
    let total = base_value(1);\n\
// spacer-b1\n// spacer-b2\n// spacer-b3\n// spacer-b4\n// spacer-b5\n// spacer-b6\n\
// import-placeholder-1\n// import-placeholder-2\n// import-placeholder-3\n\
// tail\n";
    let ours = "// Bosk AI conflict demo\n\
fn mode() -> &'static str {\n\
    \"main_fast\"\n\
}\n\
// spacer-a1\n// spacer-a2\n// spacer-a3\n// spacer-a4\n// spacer-a5\n// spacer-a6\n\
let total  =  base_value(1);\n\
// spacer-b1\n// spacer-b2\n// spacer-b3\n// spacer-b4\n// spacer-b5\n// spacer-b6\n\
use crate::alpha;\nuse crate::beta;\nuse crate::gamma;\n\
// tail\n";
    let theirs = "// Bosk AI conflict demo\n\
fn mode() -> &'static str {\n\
    \"feature_new\"\n\
}\n\
// spacer-a1\n// spacer-a2\n// spacer-a3\n// spacer-a4\n// spacer-a5\n// spacer-a6\n\
    let   total = base_value(1);\n\
// spacer-b1\n// spacer-b2\n// spacer-b3\n// spacer-b4\n// spacer-b5\n// spacer-b6\n\
use crate::gamma;\nuse crate::beta;\nuse crate::alpha;\n\
// tail\n";

    std::fs::write(dir.join("src/demo.rs"), base).expect("write demo base");
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "base commit"]);
    run_git(&["switch", "-q", "-c", "feature"]);
    std::fs::write(dir.join("src/demo.rs"), theirs).expect("write demo feature");
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "feature change"]);
    run_git(&["switch", "-q", "main"]);
    std::fs::write(dir.join("src/demo.rs"), ours).expect("write demo main");
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "main change"]);
    let merge = run_git(&["merge", "feature"]);
    assert!(
        !merge.status.success(),
        "expected real merge conflict for AI demo fixture"
    );
    println!(
        "AICONFLICTDEMO fixture ready repo={} (real merge conflict in src/demo.rs; fake provider only, no real LLM API calls)",
        dir.display()
    );
    dir
}

/// 真机截图演示专用 fake provider（label 明确声明本地假模型，绝不冒充真实 API 实测）。
struct DemoAiProvider;

impl ai_resolver::AiProvider for DemoAiProvider {
    fn provider_label(&self) -> String {
        "DemoFakeProvider (本地演示·非真实模型)".to_string()
    }

    fn resolve(
        &self,
        request: &ai_resolver::ResolutionRequest,
    ) -> Result<ai_resolver::ResolutionResponse, ai_resolver::AiError> {
        let resolutions = request
            .hunk_ids
            .iter()
            .map(|hunk_id| ai_resolver::ModelResolution {
                hunk_id: *hunk_id,
                resolution: ai_resolver::ModelResolutionKind::Theirs,
                resolved_text: None,
                reason: "演示 fake provider：建议采用传入侧修改以保留新逻辑（本地假模型，非真实 API 输出）"
                    .to_string(),
                confidence: 0.86,
            })
            .collect();
        Ok(ai_resolver::ResolutionResponse {
            resolutions,
            model: Some("demo-fake-local".to_string()),
        })
    }
}

// ---------------------------------------------------------------------------
// --ai-commit-msg-demo 夹具（issue #135：真实 git 仓库 + 明确标注 fake provider）
// ---------------------------------------------------------------------------

/// 构造带 conventional 历史、2 个暂存文件 + 1 个未暂存脏文件 + 1 个未跟踪文件的
/// 真实 git 仓库（位于 `%TEMP%`，不触碰任何真实仓库）。
fn build_ai_commit_msg_demo_fixture() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bosk-ai-commit-msg-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create ai commit demo src");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .stdin(Stdio::null())
            .output()
            .expect("spawn git in ai commit demo fixture");
        assert!(
            out.status.success(),
            "git {args:?} failed in ai commit demo: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.email", "demo@bosk.local"]);
    run_git(&["config", "user.name", "Bosk Commit Demo"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "commit.gpgsign", "false"]);

    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn greet() -> &'static str {\n    \"hello\"\n}\n",
    )
    .expect("write demo lib base");
    std::fs::write(
        dir.join("src/panel.rs"),
        "pub struct Panel {\n    pub title: String,\n}\n",
    )
    .expect("write demo panel base");
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "feat: add greeting and panel types"]);

    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn greet() -> &'static str {\n    \"hello\"\n}\n\npub fn greet_named(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n",
    )
    .expect("write staged lib change");
    let draft_buffer = (1..=22)
        .map(|i| format!("// draft buffer item {i:02}: keep subject and body separate\n"))
        .collect::<String>()
        + "pub struct DraftBuffer {\n    pub subject: String,\n    pub body: Option<String>,\n}\n";
    std::fs::write(dir.join("src/commit_draft.rs"), draft_buffer).expect("write staged draft file");
    run_git(&["add", "src/lib.rs", "src/commit_draft.rs"]);

    // 未暂存脏文件（含演示标记，验证不进入普通提交上下文）。
    std::fs::write(
        dir.join("src/panel.rs"),
        "pub struct Panel {\n    pub title: String,\n    pub draft: String,\n}\n// UNSTAGED_DEMO_MARKER_NOT_FOR_NORMAL_DIFF\n",
    )
    .expect("write unstaged change");
    // 未跟踪文件（仅文件名可能列出，内容绝不进入 diff）。
    std::fs::write(dir.join("scratch_notes.txt"), "untracked scratch notes\n")
        .expect("write untracked file");

    println!(
        "AICOMMITDEMO fixture ready repo={} (2 staged files, 1 unstaged dirty, 1 untracked; fake provider only, no real LLM API calls)",
        dir.display()
    );
    dir
}

/// 真机截图演示专用 commit-msg fake provider（label 明确标注本地假模型，绝不冒充真实 LLM）。
struct DemoCommitProvider {
    scene: String,
}

impl ai_resolver::AiProvider for DemoCommitProvider {
    fn provider_label(&self) -> String {
        "DemoCommitFake (本地演示·非真实模型)".to_string()
    }

    fn resolve(
        &self,
        _request: &ai_resolver::ResolutionRequest,
    ) -> Result<ai_resolver::ResolutionResponse, ai_resolver::AiError> {
        Err(ai_resolver::AiError::InvalidResponse(
            "DemoCommitProvider 仅用于 commit-msg 演示".to_string(),
        ))
    }

    fn complete(
        &self,
        request: &ai_resolver::CompletionRequest,
    ) -> Result<ai_resolver::CompletionResponse, ai_resolver::AiError> {
        if self.scene == "fallback" {
            return Err(ai_resolver::AiError::Http {
                status: 503,
                message: "demo fake provider 模拟服务不可用（触发本地规则模板回退）".to_string(),
            });
        }
        let prompt = &request.user_prompt;
        let payload = if prompt.contains("附加风格要求") && prompt.contains("更简洁") {
            serde_json::json!({
                "subject": "feat: 新增草稿缓冲区",
                "type": "feat",
                "confidence": 0.88
            })
        } else if prompt.contains("附加风格要求") && prompt.contains("更详细") {
            serde_json::json!({
                "subject": "feat: 新增草稿缓冲区并扩展命名问候能力",
                "body": "- 新增 DraftBuffer 结构，分离保存 subject 与可选 body\n- 新增 greet_named 按名称生成问候语\n- 保持原有 greet 行为不变，兼容现有调用",
                "type": "feat",
                "confidence": 0.91
            })
        } else if prompt.contains("附加风格要求") && prompt.contains("换措辞") {
            serde_json::json!({
                "subject": "feat: 引入提交草稿缓冲类型与自定义问候",
                "body": "以 DraftBuffer 组织提交草稿文本，并补充 greet_named 接口。",
                "type": "feat",
                "confidence": 0.86
            })
        } else {
            serde_json::json!({
                "subject": "feat: 新增草稿缓冲区并支持命名问候",
                "body": "新增 DraftBuffer 保存 subject/body 草稿；greet_named 支持自定义名称问候。",
                "type": "feat",
                "confidence": 0.92
            })
        };
        Ok(ai_resolver::CompletionResponse {
            content: serde_json::to_string(&payload).unwrap_or_default(),
            model: Some("demo-commit-fake-local".to_string()),
        })
    }
}

// ---------------------------------------------------------------------------
// --batch-demo 夹具（issue #89：真实多仓 + 本地 bare 远端，供预检/运行截图）
// ---------------------------------------------------------------------------

fn git_in(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_AUTHOR_NAME", "Bosk Batch Demo")
        .env("GIT_AUTHOR_EMAIL", "demo@bosk.local")
        .env("GIT_COMMITTER_NAME", "Bosk Batch Demo")
        .env("GIT_COMMITTER_EMAIL", "demo@bosk.local")
        .stdin(Stdio::null())
        .output()
        .expect("spawn git in batch demo fixture")
}

fn git_ok_in(dir: &std::path::Path, args: &[&str]) {
    let out = git_in(dir, args);
    assert!(
        out.status.success(),
        "batch demo git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 构造 batch demo 工作区根，返回 `(workspace_root, active_repo)`。
fn build_batch_demo_fixture() -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("bosk-batch-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create batch demo workspace");

    let bare = root.join("remote.git");
    std::fs::create_dir_all(&bare).expect("create batch demo bare");
    git_ok_in(&bare, &["init", "--bare", "-b", "main"]);
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).expect("create batch demo seed");
    git_ok_in(&seed, &["init", "-b", "main"]);
    git_ok_in(&seed, &["config", "user.email", "demo@bosk.local"]);
    git_ok_in(&seed, &["config", "user.name", "Bosk Batch Demo"]);
    git_ok_in(&seed, &["config", "core.autocrlf", "false"]);
    git_ok_in(&seed, &["config", "commit.gpgsign", "false"]);
    std::fs::write(seed.join("base.txt"), "base\n").expect("write demo base");
    git_ok_in(&seed, &["add", "."]);
    git_ok_in(&seed, &["commit", "-m", "base commit", "-q"]);
    git_ok_in(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git_ok_in(&seed, &["push", "-u", "origin", "main"]);

    let clone_repo = |name: &str| -> PathBuf {
        let dir = workspace.join(name);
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
            .current_dir(&workspace)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git clone in batch demo fixture");
        assert!(
            out.status.success(),
            "batch demo clone failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        git_ok_in(&dir, &["config", "user.email", "demo@bosk.local"]);
        git_ok_in(&dir, &["config", "user.name", "Bosk Batch Demo"]);
        git_ok_in(&dir, &["config", "core.autocrlf", "false"]);
        git_ok_in(&dir, &["config", "commit.gpgsign", "false"]);
        dir
    };

    let clean = clone_repo("repo-clean");
    let dirty = clone_repo("repo-dirty");
    let broken = clone_repo("repo-broken");
    std::fs::write(dirty.join("dirty.txt"), "uncommitted demo change\n")
        .expect("write demo dirty file");
    git_ok_in(
        &broken,
        &[
            "remote",
            "set-url",
            "origin",
            root.join("missing-remote.git").to_str().unwrap(),
        ],
    );
    let no_upstream = workspace.join("repo-no-upstream");
    std::fs::create_dir_all(&no_upstream).expect("create no-upstream repo");
    git_ok_in(&no_upstream, &["init", "-b", "main"]);
    git_ok_in(&no_upstream, &["config", "user.email", "demo@bosk.local"]);
    git_ok_in(&no_upstream, &["config", "user.name", "Bosk Batch Demo"]);
    git_ok_in(&no_upstream, &["config", "core.autocrlf", "false"]);
    git_ok_in(&no_upstream, &["config", "commit.gpgsign", "false"]);
    std::fs::write(no_upstream.join("local.txt"), "local only\n").expect("write local demo file");
    git_ok_in(&no_upstream, &["add", "."]);
    git_ok_in(&no_upstream, &["commit", "-m", "local commit", "-q"]);

    println!(
        "BATCHDEMO fixture ready workspace={} active={}",
        workspace.display(),
        clean.display()
    );
    (workspace, clean)
}

// ---------------------------------------------------------------------------
// --sidebar-bench 夹具仓库（issue #17：5,000 refs 真实 git refs，非 mock）
// ---------------------------------------------------------------------------

/// 侧栏 bench 夹具：临时仓库 + 5,001 refs（2,500 本地分支 + 1,500 远程分支
/// 分布在 origin/upstream/fork + 1,000 轻量标签 + 1 个 annotated tag）。
fn build_sidebar_bench_fixture() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bosk-sidebar-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create sidebar bench repo dir");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git in sidebar fixture");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let git_in = |args: &[&str], input: &str| {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git --stdin in sidebar fixture");
        child
            .stdin
            .take()
            .expect("git stdin")
            .write_all(input.as_bytes())
            .expect("write git stdin");
        let out = child.wait_with_output().expect("wait git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "bench@bosk.local"]);
    git(&["config", "user.name", "Bosk Sidebar Bench"]);
    git(&["config", "core.autocrlf", "false"]);
    std::fs::write(dir.join("README.md"), "# sidebar bench fixture\n").expect("write readme");
    git(&["add", "."]);
    git(&["commit", "-m", "base commit", "-q"]);
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("rev-parse HEAD");
    let head = String::from_utf8(out.stdout)
        .expect("utf8 rev-parse")
        .trim()
        .to_string();

    const LOCAL: usize = 2_500;
    const REMOTE: usize = 1_500;
    const TAGS: usize = 1_000;
    let mut input = String::with_capacity((LOCAL + REMOTE + TAGS) * 72);
    for i in 0..LOCAL {
        input.push_str(&format!("create refs/heads/branch-{i:04} {head}\n"));
    }
    for i in 0..REMOTE {
        let remote = ["origin", "upstream", "fork"][i % 3];
        input.push_str(&format!(
            "create refs/remotes/{remote}/feature-{i:04} {head}\n"
        ));
    }
    for i in 0..TAGS {
        input.push_str(&format!("create refs/tags/v1.0.{i:04} {head}\n"));
    }
    git_in(&["update-ref", "--stdin"], &input);
    git(&["tag", "-a", "-m", "annotated bench tag", "v9.0.0", "HEAD"]);
    println!(
        "SIDEBARBENCH fixture ready repo={} refs={} (local={LOCAL} remote={REMOTE} tags={TAGS}+1 annotated)",
        dir.display(),
        LOCAL + REMOTE + TAGS + 1
    );
    dir
}

// ---------------------------------------------------------------------------
// --diff-bench 夹具仓库（issue #19 实测口径：真实 git 提交，非合成 patch）
// ---------------------------------------------------------------------------

/// diff bench 夹具：临时仓库 + 普通 commit（≤2000 行 diff）+ 大 commit
///（50k 行 diff）。返回 (repo 路径, small oid, large oid, 大文件路径, 大文件新增行数)。
fn build_diff_bench_fixture() -> (PathBuf, Oid, Oid, String, usize) {
    let dir = std::env::temp_dir().join(format!("bosk-workbench-diffbench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("create fixture dir");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git in fixture");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let rev = |r: &str| -> Oid {
        let out = Command::new("git")
            .args(["rev-parse", r])
            .current_dir(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("rev-parse");
        Oid::from_hex(String::from_utf8(out.stdout).expect("utf8").trim())
            .expect("oid from rev-parse")
    };

    git(&["init", "-b", "main"]);
    git(&["config", "user.email", "bench@bosk.local"]);
    git(&["config", "user.name", "Bosk Diff Bench"]);
    git(&["config", "core.autocrlf", "false"]);

    // base：两个小文件。
    std::fs::write(dir.join("src/lib.rs"), base_lines("base", 300).join("\n")).expect("write");
    std::fs::write(dir.join("readme.md"), "# diff bench fixture\n").expect("write");
    git(&["add", "."]);
    git(&["commit", "-m", "base commit", "-q"]);

    // 普通 commit（≤2000 行 diff）：改写 lib.rs 的一半 + 追加 + 新文件。
    let mut lib = base_lines("v1", 300);
    for line in lib.iter_mut().skip(150) {
        *line = format!("{line} // edited");
    }
    lib.extend((300..450).map(|i| format!("appended line {i}")));
    std::fs::write(dir.join("src/lib.rs"), lib.join("\n")).expect("write");
    std::fs::write(
        dir.join("src/feature.rs"),
        (0..600)
            .map(|i| format!("feature fn {i}() {{}}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write");
    git(&["add", "."]);
    git(&["commit", "-m", "small commit for diff bench", "-q"]);
    let small = rev("HEAD");

    // 大 commit：新增 50,000 行文件（50k 行 diff）。
    let large_lines = 50_000usize;
    std::fs::write(
        dir.join("src/big_50k.txt"),
        (0..large_lines)
            .map(|i| format!("line {i:06}: {}", "x".repeat(30)))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .expect("write big file");
    git(&["add", "."]);
    git(&[
        "commit",
        "-m",
        "large commit (50k lines) for diff bench",
        "-q",
    ]);
    let large = rev("HEAD");

    println!(
        "DIFFBENCH fixture ready repo={} small={} large={} large_added={large_lines}",
        dir.display(),
        small.hex_prefix(7),
        large.hex_prefix(7),
    );
    (
        dir,
        small,
        large,
        "src/big_50k.txt".to_string(),
        large_lines,
    )
}

fn base_lines(tag: &str, count: usize) -> Vec<String> {
    (0..count).map(|i| format!("{tag} line {i}")).collect()
}

// ---------------------------------------------------------------------------
// --columns-demo 夹具仓库组（issue #50：6 个真实 git 仓库，分列视图）
// ---------------------------------------------------------------------------

/// 构造 6 个真实 git 仓库：不同分支 / ahead-behind / dirty 状态，供分列视图
/// 演示与截图。返回 6 个仓库路径（首列聚焦，其余仅轻量状态行）。
fn build_columns_demo_fixture() -> Vec<PathBuf> {
    let root = std::env::temp_dir().join(format!("bosk-columns-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create columns demo dir");
    let mut repos = Vec::new();
    for index in 0..6usize {
        let repo = root.join(format!("repo-{:02}", index + 1));
        std::fs::create_dir_all(&repo).expect("create demo repo dir");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .expect("spawn git in columns demo fixture");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "demo@bosk.local"]);
        git(&["config", "user.name", "Bosk Columns Demo"]);
        git(&["config", "core.autocrlf", "false"]);
        git(&["config", "commit.gpgsign", "false"]);
        let branch = match index {
            1 => "feature/columns",
            3 => "fix/diff",
            _ => "main",
        };
        for step in 0..4 {
            let file = format!("src/module_{step}.rs");
            let path = repo.join(&file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("mkdir demo src");
            }
            std::fs::write(
                &path,
                format!(
                    "// repo {} step {}\nfn main() {{\n    println!(\"repo {} step {}\");\n}}\n",
                    index + 1,
                    step,
                    index + 1,
                    step
                ),
            )
            .expect("write demo file");
            git(&["add", "."]);
            git(&[
                "commit",
                "-q",
                "-m",
                &format!("repo {} commit {}", index + 1, step + 1),
            ]);
        }
        if index == 1 {
            git(&["branch", "-M", branch]);
        }
        if index % 2 == 1 {
            std::fs::write(repo.join("README-dirty.md"), "dirty worktree for demo\n")
                .expect("write dirty file");
        }
        repos.push(repo);
    }
    println!(
        "COLUMNSDEMO fixture ready root={} repos={}",
        root.display(),
        repos.len()
    );
    repos
}

// ---------------------------------------------------------------------------
// --lfs-ssh-cred-demo 夹具（issue #126：真实 LFS 仓库 / 真实 ssh-keygen 密钥 /
// fake agent 脚本 / 多账号 MemoryTokenStore + 真实 github-accounts.json）
// ---------------------------------------------------------------------------

struct LfsSshCredDemoFixture {
    scene: String,
    root: PathBuf,
    state_dir: PathBuf,
    repos: Vec<PathBuf>,
    lfs_options: Option<lfs::LfsOptions>,
    ssh_overrides: Option<ui_workbench::SshManagerTestOverrides>,
    signing_git_config: Option<PathBuf>,
    accounts_store: Option<std::sync::Arc<github::MemoryTokenStore>>,
    prefs_section: Option<(usize, &'static str)>,
}

fn demo_real_git_program() -> PathBuf {
    #[cfg(windows)]
    let output = Command::new("where.exe").arg("git").output();
    #[cfg(not(windows))]
    let output = Command::new("which").arg("git").output();
    if let Ok(out) = output
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let candidate = PathBuf::from(line);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("git")
}

fn write_demo_script(
    dir: &Path,
    stem: &str,
    windows_lines: &[String],
    unix_lines: &[String],
) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create demo script dir");
    #[cfg(windows)]
    {
        let _ = unix_lines;
        let path = dir.join(format!("{stem}.cmd"));
        let mut content = String::from("@echo off\r\n");
        for line in windows_lines {
            content.push_str(line);
            content.push_str("\r\n");
        }
        std::fs::write(&path, content).expect("write demo cmd script");
        path
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = windows_lines;
        let path = dir.join(stem);
        let mut content = String::from("#!/bin/sh\n");
        for line in unix_lines {
            content.push_str(line);
            content.push('\n');
        }
        std::fs::write(&path, content).expect("write demo shell script");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod demo script");
        path
    }
}

fn demo_shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn demo_git_cmd(
    dir: &Path,
    global_config: &Path,
    args: &[&str],
    extra_args: &[&str],
) -> std::process::Output {
    Command::new(demo_real_git_program())
        .args(extra_args)
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Bosk Demo")
        .env("GIT_AUTHOR_EMAIL", "demo@bosk.local")
        .env("GIT_COMMITTER_NAME", "Bosk Demo")
        .env("GIT_COMMITTER_EMAIL", "demo@bosk.local")
        .stdin(Stdio::null())
        .output()
        .expect("spawn git in lfs/ssh/cred demo fixture")
}

fn demo_git_ok(dir: &Path, global_config: &Path, args: &[&str]) {
    let out = demo_git_cmd(
        dir,
        global_config,
        args,
        &["-c", "filter.lfs.clean=", "-c", "filter.lfs.smudge="],
    );
    assert!(
        out.status.success(),
        "demo git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_demo_repo(dir: &Path, global_config: &Path) {
    std::fs::create_dir_all(dir).expect("create demo repo dir");
    demo_git_ok(dir, global_config, &["init", "-q", "-b", "main"]);
    demo_git_ok(
        dir,
        global_config,
        &["config", "user.email", "demo@bosk.local"],
    );
    demo_git_ok(dir, global_config, &["config", "user.name", "Bosk Demo"]);
    demo_git_ok(dir, global_config, &["config", "core.autocrlf", "false"]);
    demo_git_ok(dir, global_config, &["config", "commit.gpgsign", "false"]);
    // 避免宿主全局 git-lfs filter-process 介入 fixture 的 git status（与集成测试同一隔离思路）。
    demo_git_ok(dir, global_config, &["config", "filter.lfs.clean", ""]);
    demo_git_ok(dir, global_config, &["config", "filter.lfs.smudge", ""]);
    demo_git_ok(dir, global_config, &["config", "filter.lfs.process", ""]);
}

fn make_demo_plain_repo(dir: &Path, global_config: &Path, title: &str) {
    init_demo_repo(dir, global_config);
    std::fs::write(
        dir.join("README.md"),
        format!("# {title}\n\nReal git fixture repo.\n"),
    )
    .expect("write demo README");
    demo_git_ok(dir, global_config, &["add", "."]);
    demo_git_ok(
        dir,
        global_config,
        &["commit", "-q", "--no-gpg-sign", "-m", title],
    );
}

fn make_demo_lfs_repo(dir: &Path, global_config: &Path) {
    init_demo_repo(dir, global_config);
    std::fs::write(
        dir.join(".gitattributes"),
        "*.psd filter=lfs diff=lfs merge=lfs -text\n*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .expect("write .gitattributes");
    std::fs::create_dir_all(dir.join("assets")).expect("mkdir assets");
    std::fs::write(
        dir.join("assets/hero.psd"),
        format!(
            "{}\noid sha256:{}\nsize 10485760\n",
            lfs::LFS_POINTER_HEADER,
            "a".repeat(64)
        ),
    )
    .expect("write psd pointer");
    std::fs::write(
        dir.join("assets/model.bin"),
        format!(
            "{}\noid sha256:{}\nsize 5242880\n",
            lfs::LFS_POINTER_HEADER,
            "b".repeat(64)
        ),
    )
    .expect("write bin pointer");
    std::fs::write(dir.join("README.md"), "# LFS fixture\n").expect("write lfs README");
    demo_git_ok(dir, global_config, &["add", "."]);
    demo_git_ok(
        dir,
        global_config,
        &[
            "commit",
            "-q",
            "--no-gpg-sign",
            "-m",
            "add LFS attributes and pointers",
        ],
    );
}

fn demo_git_without_lfs_shim(root: &Path) -> (PathBuf, PathBuf) {
    let real_git = demo_real_git_program();
    let git_win = real_git.display().to_string();
    let git_unix = real_git.to_string_lossy().replace('\\', "/");
    let empty_path = root.join("empty-path");
    std::fs::create_dir_all(&empty_path).expect("create empty path dir");
    let shim = write_demo_script(
        &root.join("bin"),
        "git-no-lfs",
        &[
            "if \"%~1\"==\"lfs\" goto nolfs".to_string(),
            "if \"%~3\"==\"lfs\" goto nolfs".to_string(),
            format!("\"{git_win}\" %*"),
            "exit /b %ERRORLEVEL%".to_string(),
            ":nolfs".to_string(),
            "echo git: 'lfs' is not a git command. See 'git --help'. 1>&2".to_string(),
            "exit /b 1".to_string(),
        ],
        &[
            "for arg in \"$@\"; do".to_string(),
            "  if [ \"$arg\" = \"lfs\" ]; then".to_string(),
            "    echo \"git: 'lfs' is not a git command. See 'git --help'.\" >&2".to_string(),
            "    exit 1".to_string(),
            "  fi".to_string(),
            "done".to_string(),
            format!("exec {} \"$@\"", demo_shell_quote(&git_unix)),
        ],
    );
    (shim, empty_path)
}

fn generate_demo_ssh_key(home: &Path, stem: &str, comment: &str) -> (PathBuf, String) {
    let ssh_dir = home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).expect("create demo .ssh");
    let keygen =
        signing::detect_ssh_keygen_program().unwrap_or_else(|| PathBuf::from("ssh-keygen"));
    let private_path = ssh_dir.join(stem);
    let out = Command::new(&keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment])
        .arg("-f")
        .arg(&private_path)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .output()
        .expect("spawn real ssh-keygen for demo");
    assert!(
        out.status.success(),
        "demo ssh-keygen {stem} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_path = ssh_dir.join(format!("{stem}.pub"));
    let fingerprint = signing::ssh_key_fingerprint(&pub_path, &keygen.to_string_lossy())
        .expect("real ssh-keygen -lf in demo");
    (pub_path, fingerprint)
}

fn demo_fake_ssh_add(
    dir: &Path,
    stem: &str,
    stdout_lines: &[String],
    stderr_lines: &[String],
    exit_code: i32,
) -> PathBuf {
    let mut win = Vec::new();
    let mut unix = Vec::new();
    for line in stdout_lines {
        win.push(format!("echo {}", line.replace('%', "%%")));
        unix.push(format!("printf '%s\\n' {}", demo_shell_quote(line)));
    }
    for line in stderr_lines {
        win.push(format!("echo {} 1>&2", line.replace('%', "%%")));
        unix.push(format!("printf '%s\\n' {} >&2", demo_shell_quote(line)));
    }
    win.push(format!("exit /b {exit_code}"));
    unix.push(format!("exit {exit_code}"));
    write_demo_script(dir, stem, &win, &unix)
}

fn build_lfs_ssh_cred_demo_fixture(scene: &str) -> LfsSshCredDemoFixture {
    let root = std::env::temp_dir().join(format!("bosk-lfs-ssh-cred-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create demo root");
    let state_dir = root.join("state");
    let global_config = root.join("demo-global.gitconfig");
    std::fs::write(&global_config, b"").expect("write demo global gitconfig");
    let repo_bg = root.join("repo-bg");
    make_demo_plain_repo(&repo_bg, &global_config, "Bosk Background Repo");

    let mut fixture = LfsSshCredDemoFixture {
        scene: scene.to_string(),
        root: root.clone(),
        state_dir,
        repos: vec![repo_bg.clone()],
        lfs_options: None,
        ssh_overrides: None,
        signing_git_config: None,
        accounts_store: None,
        prefs_section: None,
    };

    match scene {
        "lfs" | "lfs-prefs" => {
            let repo_lfs = root.join("repo-lfs");
            make_demo_lfs_repo(&repo_lfs, &global_config);
            let repo_plain = root.join("repo-plain");
            make_demo_plain_repo(&repo_plain, &global_config, "Plain Repo (No LFS)");
            let (shim, empty_path) = demo_git_without_lfs_shim(&root);
            fixture.lfs_options = Some(
                lfs::LfsOptions::new()
                    .with_git_program(shim)
                    .with_env("PATH", empty_path),
            );
            if scene == "lfs" {
                fixture.repos = vec![repo_lfs, repo_plain];
            } else {
                fixture.repos = vec![repo_lfs];
                fixture.prefs_section = Some((7, "repository-lfs-item"));
            }
        }
        "ssh" | "ssh-unavailable" | "gpg-missing" | "gpg-available" => {
            let home = root.join("home");
            let (_, fp_id) = generate_demo_ssh_key(&home, "id_ed25519", "alice@example.com");
            let (agent_script, gpg_program) = if scene == "ssh" || scene == "gpg-available" {
                let (_, fp_work) =
                    generate_demo_ssh_key(&home, "work_ed25519", "work-team@example.com");
                let _ = fp_work;
                let script = demo_fake_ssh_add(
                    &root.join("bin"),
                    "ssh-add-fixture",
                    &[
                        format!("256 {fp_id} alice@example.com (ED25519)"),
                        "256 SHA256:DemoAgentOnlyFingerprint0000000000000000000 agent-only@example.com (ED25519)"
                            .to_string(),
                    ],
                    &[],
                    0,
                );
                (script, None)
            } else if scene == "ssh-unavailable" {
                let script = demo_fake_ssh_add(
                    &root.join("bin"),
                    "ssh-add-fixture",
                    &[],
                    &["Error connecting to agent: No such file or directory".to_string()],
                    2,
                );
                (script, None)
            } else {
                let script = demo_fake_ssh_add(
                    &root.join("bin"),
                    "ssh-add-fixture",
                    &[format!("256 {fp_id} alice@example.com (ED25519)")],
                    &[],
                    0,
                );
                let missing_gpg = root.join("bin").join("bosk-missing-gpg");
                let cfg_out = Command::new(demo_real_git_program())
                    .args(["config", "--global", "gpg.program", "/opt/bosk-missing-gpg"])
                    .env("GIT_CONFIG_GLOBAL", &global_config)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .output()
                    .expect("git config gpg.program for demo");
                assert!(cfg_out.status.success());
                (script, Some(missing_gpg.to_string_lossy().into_owned()))
            };
            fixture.ssh_overrides = Some(ui_workbench::SshManagerTestOverrides {
                ssh_dir: None,
                home_dir: Some(home.clone()),
                ssh_keygen_program: signing::detect_ssh_keygen_program(),
                ssh_add_program: Some(agent_script),
                auth_sock: Some(home.join("agent.sock")),
                gpg_program,
                git_config_global: Some(global_config.clone()),
            });
            fixture.signing_git_config = Some(global_config.clone());
            fixture.repos = vec![repo_bg.clone()];
            fixture.prefs_section = Some((
                2,
                if scene == "gpg-missing" || scene == "gpg-available" {
                    "gpg-environment-item"
                } else {
                    "ssh-agent-manager-item"
                },
            ));
        }
        "accounts" => {
            use github::{
                AccountManager, GITHUB_KEYCHAIN_SERVICE, GitHubHost, SecretToken, TokenStore,
            };
            let store = std::sync::Arc::new(github::MemoryTokenStore::new());
            {
                let manager = AccountManager::in_state_dir(store.as_ref(), &fixture.state_dir);
                manager
                    .add_account(
                        &GitHubHost::github_com(),
                        "octocat",
                        &SecretToken::new("ghp_demo_fake_token_only_in_memory_1"),
                    )
                    .expect("seed demo account octocat");
                let ghe = GitHubHost::parse("ghe.example.com").expect("demo GHE host");
                let record = manager
                    .add_account(
                        &ghe,
                        "release-bot",
                        &SecretToken::new("ghp_demo_fake_token_only_in_memory_2"),
                    )
                    .expect("seed demo account release-bot");
                // 移除第二个 token，让演示截图同时展示「已配置」与「未配置 / 未连接」两种状态。
                store
                    .delete(GITHUB_KEYCHAIN_SERVICE, &record.keychain_account())
                    .expect("delete demo token for release-bot");
            }
            fixture.accounts_store = Some(store);
            fixture.repos = vec![repo_bg.clone()];
            fixture.prefs_section = Some((4, "multi-account-overview-item"));
        }
        other => panic!("unknown --lfs-ssh-cred-demo scene: {other}"),
    }
    fixture
}

fn main() {
    let cli = parse_cli();
    let fixture_started = Instant::now();
    let conflict_demo_fixture = if cli.conflict_demo {
        Some(build_conflict_demo_fixture())
    } else {
        None
    };
    let diff_bench_fixture = if cli.diff_bench {
        Some(build_diff_bench_fixture())
    } else {
        None
    };
    let sidebar_bench_fixture = if cli.sidebar_bench {
        Some(build_sidebar_bench_fixture())
    } else {
        None
    };
    let columns_demo_fixture = if cli.columns_demo {
        Some(build_columns_demo_fixture())
    } else {
        None
    };
    let batch_demo_fixture = if cli.batch_demo {
        Some(build_batch_demo_fixture())
    } else {
        None
    };
    let blame_demo_fixture = if cli.blame_demo {
        Some(build_blame_demo_fixture())
    } else {
        None
    };
    let lfs_ssh_cred_fixture = cli
        .lfs_ssh_cred_demo
        .as_ref()
        .map(|scene| build_lfs_ssh_cred_demo_fixture(scene));
    let ai_demo_fixture = cli
        .ai_conflict_demo
        .as_ref()
        .map(|_| build_ai_conflict_demo_fixture());
    let ai_commit_demo_fixture = cli
        .ai_commit_demo
        .as_ref()
        .map(|_| build_ai_commit_msg_demo_fixture());
    if diff_bench_fixture.is_some() {
        println!(
            "DIFFBENCH fixture built in {:.1}s",
            fixture_started.elapsed().as_secs_f64()
        );
    }
    let bench_repo = cli
        .bench_repo
        .clone()
        .unwrap_or_else(|| PathBuf::from(BENCH_DEFAULT_REPO));
    let repos = if let Some(fixture) = &lfs_ssh_cred_fixture {
        fixture.repos.clone()
    } else if cli.status_bench {
        // status bench：dirty-50k 夹具（--repo 可覆盖）。
        vec![
            cli.bench_repo
                .clone()
                .unwrap_or_else(|| PathBuf::from(STATUS_BENCH_DEFAULT_REPO)),
        ]
    } else if let Some(dir) = &ai_demo_fixture {
        vec![dir.clone()]
    } else if let Some(dir) = &ai_commit_demo_fixture {
        vec![dir.clone()]
    } else if let Some(dir) = &conflict_demo_fixture {
        vec![dir.clone()]
    } else if let Some(repos) = &columns_demo_fixture {
        repos.clone()
    } else if let Some((_, active)) = &batch_demo_fixture {
        vec![active.clone()]
    } else if let Some((dir, _)) = &blame_demo_fixture {
        vec![dir.clone()]
    } else if let Some(dir) = &sidebar_bench_fixture {
        vec![dir.clone()]
    } else if let Some((dir, ..)) = &diff_bench_fixture {
        // diff bench：单仓库标签（夹具仓库）。
        vec![dir.clone()]
    } else if cli.bench {
        // bench：单仓库标签（首屏/滚动/跳转实测，§6.4 预算口径）。
        vec![bench_repo]
    } else {
        cli.repos
    };
    let state_dir = if let Some(fixture) = &lfs_ssh_cred_fixture {
        fixture.state_dir.clone()
    } else {
        match cli.state_dir {
            Some(dir) => dir,
            // 拿不到应用数据目录时退回临时目录，保持持久化可用、可观察。
            // bench 默认用一次性临时目录：不读用户已存布局（保证默认装配），
            // 也不污染真实布局文件。
            None if cli.bench
                || cli.diff_bench
                || cli.sidebar_bench
                || cli.status_bench
                || cli.conflict_demo
                || cli.ai_conflict_demo.is_some()
                || cli.ai_commit_demo.is_some()
                || cli.columns_demo
                || cli.batch_demo
                || cli.blame_demo
                || cli.lfs_ssh_cred_demo.is_some() =>
            {
                std::env::temp_dir().join(format!("bosk-workbench-bench-{}", std::process::id()))
            }
            None => {
                default_state_dir().unwrap_or_else(|| std::env::temp_dir().join("bosk-workbench"))
            }
        }
    };
    let layout_store = LayoutStore::new(&state_dir);
    let workspace_hub = WorkspaceHub::new(&state_dir);
    if let Some((workspace, _)) = &batch_demo_fixture {
        let _ = workspace_hub.add_root(workspace);
    }
    for root in &cli.workspace_roots {
        match workspace_hub.add_root(root) {
            Ok(true) => println!("ui-workbench: workspace root added: {}", root.display()),
            Ok(false) => println!(
                "ui-workbench: workspace root already present: {}",
                root.display()
            ),
            Err(err) => eprintln!(
                "ui-workbench: add workspace root {} failed: {err}",
                root.display()
            ),
        }
    }
    workspace_hub.start();
    let mut saved = match layout_store.load() {
        Ok(state) => state,
        Err(err) => {
            eprintln!("ui-workbench: load layout failed, using defaults: {err}");
            None
        }
    };
    // 分层设置：内置默认 ← 用户 settings.json ← 仓库级覆盖（.git/bosk-settings.json）。
    let mut settings_store = match SettingsStore::open(&state_dir, repos.first().cloned()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("ui-workbench: load settings failed, using defaults: {err}");
            SettingsStore::new(&state_dir, repos.first().cloned())
        }
    };
    if let Some(scene) = &cli.ai_conflict_demo
        && scene != "unconfigured"
    {
        use ui_workbench::settings_keys as ai_keys;
        let _ = settings_store.set_user(ai_keys::AI_PROVIDER_KIND, serde_json::json!("deepseek"));
        let _ = settings_store.set_user(
            ai_keys::AI_BASE_URL,
            serde_json::json!("https://api.deepseek.com/v1"),
        );
        let _ = settings_store.set_user(ai_keys::AI_MODEL, serde_json::json!("deepseek-chat"));
        let _ =
            settings_store.set_user(ai_keys::AI_KEY_REF, serde_json::json!("demo-fake-key-ref"));
    }
    if let Some(scene) = &cli.ai_commit_demo {
        use ui_workbench::settings_keys as ai_keys;
        if scene != "unconfigured" {
            let _ =
                settings_store.set_user(ai_keys::AI_PROVIDER_KIND, serde_json::json!("deepseek"));
            let _ = settings_store.set_user(
                ai_keys::AI_BASE_URL,
                serde_json::json!("https://api.deepseek.com/v1"),
            );
            let _ = settings_store.set_user(ai_keys::AI_MODEL, serde_json::json!("deepseek-chat"));
            let _ = settings_store.set_user(
                ai_keys::AI_KEY_REF,
                serde_json::json!("demo-commit-fake-key-ref"),
            );
        }
    }
    // remember_tabs 已接入布局持久化：关闭后本次启动不恢复标签。
    if !settings_store.resolve().general.remember_tabs {
        saved = None;
    }
    if cli.bench || cli.diff_bench || cli.sidebar_bench || cli.status_bench || cli.conflict_demo {
        saved = None; // bench 永远默认装配
    }
    if cli.columns_demo {
        saved = None;
    }
    if cli.batch_demo {
        saved = None;
    }
    if cli.blame_demo {
        saved = None;
    }
    if cli.ai_conflict_demo.is_some() || cli.ai_commit_demo.is_some() {
        saved = None;
    }
    if cli.lfs_ssh_cred_demo.is_some() {
        saved = None;
    }
    let ai_demo_scene = cli.ai_conflict_demo.clone();
    let ai_demo_repo = ai_demo_fixture.clone();
    let ai_commit_demo_scene = cli.ai_commit_demo.clone();
    let ai_commit_demo_repo = ai_commit_demo_fixture.clone();
    let ai_commit_consent_path = state_dir.join("ai-consent.json");
    let lfs_ssh_demo_lfs = lfs_ssh_cred_fixture
        .as_ref()
        .and_then(|fixture| fixture.lfs_options.clone());
    let lfs_ssh_demo_ssh = lfs_ssh_cred_fixture
        .as_ref()
        .and_then(|fixture| fixture.ssh_overrides.clone());
    let lfs_ssh_demo_signing_cfg = lfs_ssh_cred_fixture
        .as_ref()
        .and_then(|fixture| fixture.signing_git_config.clone());
    let lfs_ssh_demo_accounts = lfs_ssh_cred_fixture
        .as_ref()
        .and_then(|fixture| fixture.accounts_store.clone());
    let lfs_ssh_demo_prefs = lfs_ssh_cred_fixture
        .as_ref()
        .and_then(|fixture| fixture.prefs_section);
    if let Some(fixture) = &lfs_ssh_cred_fixture {
        println!(
            "LFS_SSH_CRED_DEMO scene={} root={} state_dir={} repos={:?}",
            fixture.scene,
            fixture.root.display(),
            fixture.state_dir.display(),
            fixture.repos
        );
    }
    println!(
        "ui-workbench: repos={:?} state_dir={} bench={} diff_bench={} sidebar_bench={} status_bench={} conflict_demo={} bench_count={}",
        repos,
        layout_store.dir().display(),
        cli.bench,
        cli.diff_bench,
        cli.sidebar_bench,
        cli.status_bench,
        cli.conflict_demo,
        cli.bench_count,
    );

    let diff_bench_run = diff_bench_fixture.map(|(_, small, large, path, added)| DiffBenchRun {
        small,
        large,
        large_path: path,
        large_added: added,
    });

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.bind_keys(tab_action_bindings());
            cx.bind_keys(preferences_key_bindings());
            register_workbench_panels(cx);
            install_workspace_hub(cx, workspace_hub.clone());
            if !cli.workspace_roots.is_empty() {
                cx.set_global(RepoListAutoFocus);
            }
            cx.set_global(SettingsGlobal {
                store: settings_store,
            });
            if let Some(options) = lfs_ssh_demo_lfs.clone() {
                ui_workbench::configure_lfs_test_overrides(cx, options);
            }
            if let Some(overrides) = lfs_ssh_demo_ssh.clone() {
                ui_workbench::configure_ssh_manager_test_overrides(cx, overrides);
            }
            if let Some(global_cfg) = lfs_ssh_demo_signing_cfg.clone() {
                cx.set_global(ui_workbench::SigningTestOverrides {
                    git_config_global: Some(global_cfg),
                    gpg_keys: Some(Vec::new()),
                    ssh_keys: Some(Vec::new()),
                    ..ui_workbench::SigningTestOverrides::default()
                });
            }
            if let Some(store) = lfs_ssh_demo_accounts.clone() {
                cx.set_global(ui_workbench::AccountCredentialsTestOverrides {
                    token_store: Some(store),
                    index_path: None,
                    connection_host: None,
                });
            }
            if let Some(scene) = &ai_demo_scene {
                use ai_resolver::AiProvider as _;
                use std::sync::Arc;
                let creds = Arc::new(ai_resolver::MemoryCredentialStore::new());
                if scene != "unconfigured" {
                    // 写入内存凭据存储（非真实 OS keychain），界面只显示「已配置」状态。
                    let _ = ai_resolver::save_api_key(
                        creds.as_ref(),
                        "demo-fake-key-ref",
                        "demo-fake-not-a-real-key",
                    );
                }
                let provider: Option<Arc<dyn ai_resolver::AiProvider>> = if scene == "unconfigured"
                {
                    None
                } else {
                    Some(Arc::new(DemoAiProvider))
                };
                ui_workbench::configure_ai_test_overrides(
                    cx,
                    ui_workbench::AiTestOverrides {
                        credentials: Some(creds),
                        provider,
                        consent_path: None,
                        consent_in_memory: true,
                    },
                );
                if (scene == "prefs" || scene == "prefs-key")
                    && let Some(repo) = &ai_demo_repo
                {
                    let provider_label = DemoAiProvider.provider_label();
                    let provider_id = format!("override:{provider_label}");
                    let _ = ui_workbench::grant_conflict_ai_consent(
                        &repo.to_string_lossy(),
                        &provider_id,
                        cx,
                    );
                }
                cx.set_global(ConflictDemoRun { hold_ms: 600_000 });
                cx.set_global(ui_workbench::AiConflictDemoRun {
                    scene: scene.clone(),
                    stage: 0,
                });
            }
            if let Some(scene) = &ai_commit_demo_scene {
                use std::sync::Arc;
                let creds = Arc::new(ai_resolver::MemoryCredentialStore::new());
                if scene != "unconfigured" {
                    let _ = ai_resolver::save_api_key(
                        creds.as_ref(),
                        "demo-commit-fake-key-ref",
                        "demo-fake-not-a-real-key",
                    );
                }
                let provider: Option<Arc<dyn ai_resolver::AiProvider>> = if scene == "unconfigured"
                {
                    None
                } else {
                    Some(Arc::new(DemoCommitProvider {
                        scene: scene.clone(),
                    }))
                };
                ui_workbench::configure_ai_test_overrides(
                    cx,
                    ui_workbench::AiTestOverrides {
                        credentials: Some(creds),
                        provider,
                        consent_path: Some(ai_commit_consent_path.clone()),
                        consent_in_memory: false,
                    },
                );
                if scene == "prefs"
                    && let Some(repo) = &ai_commit_demo_repo
                {
                    let repo_key = repo.to_string_lossy().into_owned();
                    let provider_id = "DemoCommitFake (本地演示·非真实模型)".to_string();
                    let provider_id = format!("override:{provider_id}");
                    let _ = ui_workbench::grant_conflict_ai_consent(&repo_key, &provider_id, cx);
                    let _ =
                        ui_workbench::grant_commit_message_ai_consent(&repo_key, &provider_id, cx);
                    let other_repo_key = format!("{}-second-repo", repo.display());
                    let handle = ui_workbench::ai_runtime_state(cx);
                    {
                        let mut guard = handle.lock().unwrap_or_else(|p| p.into_inner());
                        let _ = guard.consent.grant_consent_for(
                            &other_repo_key,
                            &provider_id,
                            ai_resolver::PURPOSE_COMMIT_MESSAGE,
                        );
                    }
                }
                cx.set_global(ui_workbench::AiCommitMsgDemoRun {
                    scene: scene.clone(),
                    stage: 0,
                });
            }
            if cli.bench {
                cx.set_global(BenchRun {
                    max_count: cli.bench_count,
                });
            }
            if let Some(run) = diff_bench_run {
                cx.set_global(run);
            }
            if cli.sidebar_bench {
                cx.set_global(SidebarBenchRun {
                    filter_query: "branch-125".to_string(),
                });
            }
            if cli.status_bench {
                cx.set_global(StatusBenchRun { hold_ms: 8000 });
            }
            if cli.conflict_demo {
                cx.set_global(ConflictDemoRun { hold_ms: 60_000 });
            }
            if cli.columns_demo {
                cx.set_global(ColumnsDemoRun { hold_ms: 60_000 });
            }
            if cli.batch_demo {
                cx.set_global(BatchDemoRun {
                    hold_ms: 60_000,
                    auto: true,
                });
            }
            if let Some((_, path)) = &blame_demo_fixture {
                cx.set_global(BlameDemoRun {
                    path: path.clone(),
                    hold_ms: 60_000,
                });
            }

            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(40.0), px(40.0)),
                    size: size(px(1400.0), px(900.0)),
                })),
                ..Default::default()
            };
            let repos = repos;
            let saved = saved.clone();
            let prefs_scene = ai_demo_scene
                .clone()
                .filter(|s| s == "prefs" || s == "prefs-key");
            let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
                // 窗口根用 Root 包一层：对话框层（Preferences）挂在 Root 上。
                let view = cx.new(|cx| WorkbenchView::new(layout_store, repos, saved, window, cx));
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            });
            if let Some(scene) = prefs_scene {
                cx.spawn(async move |cx| {
                    if let Ok((handle, _)) = open_task.await {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(700))
                            .await;
                        let _ = handle.update(cx, |_view, window, cx| {
                            if scene == "prefs-key" {
                                ui_workbench::open_preferences_ai_section(
                                    window,
                                    cx,
                                    "ai-api-key-item",
                                );
                            } else {
                                ui_workbench::open_preferences_ai(window, cx);
                            }
                        });
                    }
                })
                .detach();
            } else if ai_commit_demo_scene.as_deref() == Some("prefs") {
                cx.spawn(async move |cx| {
                    if let Ok((handle, _)) = open_task.await {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(700))
                            .await;
                        let _ = handle.update(cx, |_view, window, cx| {
                            ui_workbench::open_preferences_ai_section(
                                window,
                                cx,
                                "ai-rule-template-fallback-item",
                            );
                        });
                    }
                })
                .detach();
            } else if let Some((page_ix, item_id)) = lfs_ssh_demo_prefs {
                cx.spawn(async move |cx| {
                    if let Ok((handle, _)) = open_task.await {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(700))
                            .await;
                        let _ = handle.update(cx, |_view, window, cx| {
                            ui_workbench::open_preferences_section(window, cx, page_ix, item_id);
                        });
                    }
                })
                .detach();
            } else {
                open_task.detach_and_log_err(cx);
            }
        });
}
