//! status 集成测试（issue #12）：真实临时 git 仓库，不 mock。
//!
//! 覆盖：两实现（git CLI porcelain v2 / gix status 平台）在
//! modified/added/deleted/rename/untracked（含空格、中文、折叠目录）/
//! intent-to-add/unmerged/submodule（内容脏 + 新提交）场景的集合一致；
//! 配置切换生效；unborn 空仓库；ignored 默认不透出。

use std::path::Path;
use std::process::Command;

use git_engine::{
    GitEngine, StatusEntry, StatusImpl, StatusKind, StatusState, SubmoduleState,
    compare_status_sets, open,
};

/// 夹具：临时 git 仓库（含需要一并清理的仓库外目录）。
struct Fixture {
    path: std::path::PathBuf,
    /// 额外清理项（如子模块源仓库；在夹具目录之外，Drop 时一并删除）。
    cleanup: Vec<std::path::PathBuf>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-git-engine-status-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        Fixture {
            path,
            cleanup: Vec::new(),
        }
    }

    fn engine(&self) -> git_engine::GixEngine {
        open(&self.path).expect("open fixture repo")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
        for dir in &self.cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 允许失败的 git（merge 冲突等预期非零退出）。
fn git_any(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git")
        .status
        .success()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).expect("mkdir -p");
    }
    std::fs::write(p, content).expect("write file");
}

/// 基础脏区场景：staged M/A/D/R、unstaged M/D、untracked（空格/中文/折叠
/// 目录）、intent-to-add。基线提交 6 个跟踪文件。
fn scenario_basic(name: &str) -> Fixture {
    let f = Fixture::new(name);
    let dir = &f.path;
    for (rel, content) in [
        ("base.txt", "base\n"),
        ("mod.txt", "mod v1\n"),
        ("kill.txt", "kill me\n"),
        ("ren-old.txt", "renamed content\n"),
        ("copy-src.txt", "copy content\n"),
        ("sub/deep.txt", "deep\n"),
    ] {
        write(dir, rel, content);
    }
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);

    write(dir, "base.txt", "base edited\n");
    git(dir, &["add", "base.txt"]); // staged M
    write(dir, "mod.txt", "mod v2\n"); // unstaged M
    git(dir, &["rm", "kill.txt"]); // staged D
    git(dir, &["mv", "ren-old.txt", "ren-new.txt"]); // staged R
    std::fs::copy(dir.join("copy-src.txt"), dir.join("copy-dst.txt")).expect("copy");
    git(dir, &["add", "copy-dst.txt"]); // staged A
    std::fs::remove_file(dir.join("sub/deep.txt")).expect("rm worktree"); // unstaged D
    write(dir, "untracked file.txt", "u\n");
    write(dir, "中文-未跟踪.txt", "cjk\n");
    write(dir, "newdir/inside.txt", "i\n"); // 折叠目录
    write(dir, "ita.txt", "intent\n");
    git(dir, &["add", "-N", "ita.txt"]); // intent-to-add
    f
}

/// 子模块场景：mysub 内容脏，mysub2 子仓 HEAD 领先于主仓记录的 gitlink。
fn scenario_submodules(name: &str) -> Fixture {
    let mut f = Fixture::new(name);
    let make_sub = |sub_dir: &Path| {
        let _ = std::fs::remove_dir_all(sub_dir); // 清掉上次运行的残留
        std::fs::create_dir_all(sub_dir).expect("mkdir sub");
        git(sub_dir, &["init", "-b", "main"]);
        git(sub_dir, &["config", "user.email", "test@bosk.local"]);
        git(sub_dir, &["config", "user.name", "Bosk Test"]);
        write(sub_dir, "s.txt", "s1\n");
        git(sub_dir, &["add", "."]);
        git(sub_dir, &["commit", "-m", "sm init"]);
    };
    let sm1 = f.path.parent().unwrap().join(format!("{name}-sm1-src"));
    let sm2 = f.path.parent().unwrap().join(format!("{name}-sm2-src"));
    make_sub(&sm1);
    make_sub(&sm2);
    // 子仓源在夹具目录之外，注册到 Drop 清理。
    f.cleanup.push(sm1.clone());
    f.cleanup.push(sm2.clone());
    let dir = &f.path;
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &sm1.to_string_lossy(),
            "mysub",
        ],
    );
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &sm2.to_string_lossy(),
            "mysub2",
        ],
    );
    git(dir, &["commit", "-m", "add submodules"]);
    // mysub：内容脏（S.M. 形态）。
    write(&dir.join("mysub"), "s.txt", "s2 modified\n");
    // mysub2：子仓内新提交（SC.. 形态）。
    git(
        &dir.join("mysub2"),
        &["config", "user.email", "test@bosk.local"],
    );
    git(&dir.join("mysub2"), &["config", "user.name", "Bosk Test"]);
    git(
        &dir.join("mysub2"),
        &["commit", "--allow-empty", "-m", "sm c2"],
    );
    f
}

/// 合并冲突场景：main 与 side 各改 c.txt 后 merge → `u UU`。
fn scenario_conflict(name: &str) -> Fixture {
    let f = Fixture::new(name);
    let dir = &f.path;
    write(dir, "c.txt", "base line\n");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "base"]);
    git(dir, &["checkout", "-b", "side"]);
    write(dir, "c.txt", "side line\n");
    git(dir, &["commit", "-a", "-m", "side"]);
    git(dir, &["checkout", "main"]);
    write(dir, "c.txt", "main line\n");
    git(dir, &["commit", "-a", "-m", "main"]);
    assert!(!git_any(dir, &["merge", "side"]), "merge 应冲突");
    f
}

/// 断言集合恰为期望（path → (index, worktree, kind[, orig, submodule])）。
fn assert_set(entries: &[StatusEntry], expected: &[StatusEntry]) {
    let mut actual: Vec<StatusEntry> = entries.to_vec();
    actual.sort_by(|a, b| a.path.cmp(&b.path));
    let mut expected: Vec<StatusEntry> = expected.to_vec();
    expected.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(actual, expected, "status 集合不符；实际 = {actual:#?}");
}

fn u(path: &str) -> StatusEntry {
    StatusEntry {
        path: path.into(),
        orig_path: None,
        index: None,
        worktree: None,
        kind: StatusKind::Untracked,
        submodule: None,
    }
}

// ---------------------------------------------------------------------------

#[test]
fn both_impls_parity_on_basic_dirty_scenario() {
    let f = scenario_basic("basic");
    let engine = f.engine();
    let cli = engine.status_with(StatusImpl::GitCli).expect("cli status");
    let gix = engine.status_with(StatusImpl::Gix).expect("gix status");

    let diff = compare_status_sets(&cli, &gix);
    assert!(
        diff.is_empty(),
        "两实现集合必须一致；only_cli={:?} only_gix={:?}",
        diff.only_in_a,
        diff.only_in_b
    );
    assert_eq!(diff.identical, cli.len());

    let mk = |path: &str,
              index: Option<StatusState>,
              worktree: Option<StatusState>,
              kind: StatusKind| StatusEntry {
        path: path.into(),
        orig_path: None,
        index,
        worktree,
        kind,
        submodule: None,
    };
    let mut renamed = mk(
        "ren-new.txt",
        Some(StatusState::Renamed),
        None,
        StatusKind::Renamed,
    );
    renamed.orig_path = Some("ren-old.txt".into());

    assert_set(
        &cli,
        &[
            mk(
                "base.txt",
                Some(StatusState::Modified),
                None,
                StatusKind::Modified,
            ),
            mk(
                "copy-dst.txt",
                Some(StatusState::Added),
                None,
                StatusKind::Added,
            ),
            mk("ita.txt", None, Some(StatusState::Added), StatusKind::Added),
            mk(
                "kill.txt",
                Some(StatusState::Deleted),
                None,
                StatusKind::Deleted,
            ),
            mk(
                "mod.txt",
                None,
                Some(StatusState::Modified),
                StatusKind::Modified,
            ),
            renamed,
            mk(
                "sub/deep.txt",
                None,
                Some(StatusState::Deleted),
                StatusKind::Deleted,
            ),
            u("newdir/"),
            u("untracked file.txt"),
            u("中文-未跟踪.txt"),
        ],
    );
}

#[test]
fn both_impls_parity_on_submodule_scenarios() {
    let f = scenario_submodules("sub");
    let engine = f.engine();
    let cli = engine.status_with(StatusImpl::GitCli).expect("cli status");
    let gix = engine.status_with(StatusImpl::Gix).expect("gix status");
    let diff = compare_status_sets(&cli, &gix);
    assert!(
        diff.is_empty(),
        "子模块场景两实现必须一致；only_cli={:?} only_gix={:?}",
        diff.only_in_a,
        diff.only_in_b
    );

    // CLI 输出应包含两条子模块记录，状态位与探针实测一致。
    let find = |path: &str| {
        cli.iter()
            .find(|e| e.path == path)
            .unwrap_or_else(|| panic!("missing {path}"))
    };
    let dirty = find("mysub");
    assert_eq!(dirty.kind, StatusKind::Modified);
    assert_eq!(
        dirty.submodule,
        Some(SubmoduleState {
            content_modified: true,
            ..SubmoduleState::default()
        })
    );
    let ahead = find("mysub2");
    assert_eq!(
        ahead.submodule,
        Some(SubmoduleState {
            commit_differs: true,
            ..SubmoduleState::default()
        })
    );
}

#[test]
fn both_impls_parity_on_unmerged_scenario() {
    let f = scenario_conflict("conflict");
    let engine = f.engine();
    let cli = engine.status_with(StatusImpl::GitCli).expect("cli status");
    let gix = engine.status_with(StatusImpl::Gix).expect("gix status");
    let diff = compare_status_sets(&cli, &gix);
    assert!(
        diff.is_empty(),
        "冲突场景两实现必须一致；only_cli={:?} only_gix={:?}",
        diff.only_in_a,
        diff.only_in_b
    );
    assert_eq!(cli.len(), 1, "仅 c.txt 一条 u 记录");
    let c = &cli[0];
    assert_eq!(c.path, "c.txt");
    assert_eq!(c.kind, StatusKind::Unmerged);
    assert_eq!(c.index, Some(StatusState::Unmerged));
    assert_eq!(c.worktree, Some(StatusState::Unmerged));
}

#[test]
fn unborn_repo_reports_empty_for_both_impls() {
    let f = Fixture::new("unborn");
    let engine = f.engine();
    for backend in [StatusImpl::GitCli, StatusImpl::Gix] {
        let entries = engine.status_with(backend).expect("status on unborn");
        assert!(
            entries.is_empty(),
            "{backend:?} on unborn repo: {entries:?}"
        );
    }
}

#[test]
fn impl_switch_takes_effect() {
    let f = scenario_basic("switch");
    let engine = f.engine();
    assert_eq!(engine.status_backend_last_used(), None, "初始无后端记录");

    let n_cli = engine.status_with(StatusImpl::GitCli).expect("cli").len();
    assert_eq!(engine.status_backend_last_used(), Some(StatusImpl::GitCli));
    let n_gix = engine.status_with(StatusImpl::Gix).expect("gix").len();
    assert_eq!(engine.status_backend_last_used(), Some(StatusImpl::Gix));
    assert_eq!(n_cli, n_gix, "两后端输出条数一致");

    // 默认路径（status()）= 基准选定的默认实现（见 StatusImpl 文档）。
    let _ = engine.status().expect("default status");
    assert_eq!(
        engine.status_backend_last_used(),
        Some(StatusImpl::default()),
        "默认路径必须走 StatusImpl::default()"
    );
}

#[test]
fn ignored_files_not_emitted_by_default_but_parseable() {
    let f = Fixture::new("ignored");
    let dir = &f.path;
    write(dir, ".gitignore", "build/\n*.log\n");
    git(dir, &["add", ".gitignore"]);
    git(dir, &["commit", "-m", "gitignore"]);
    write(dir, "build/junk.txt", "x\n");
    write(dir, "trace.log", "x\n");

    let engine = f.engine();
    for backend in [StatusImpl::GitCli, StatusImpl::Gix] {
        let entries = engine.status_with(backend).expect("status");
        assert!(
            entries.iter().all(|e| e.kind != StatusKind::Ignored),
            "{backend:?} 默认不得透出 ignored：{entries:?}"
        );
        assert!(entries.is_empty(), "{backend:?} 应为空集合：{entries:?}");
    }

    // 显式 --ignored 的真实 CLI 输出喂解析器：`!` 记录 → Ignored。
    let out = Command::new("git")
        .args(["-C"])
        .arg(dir)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "-z",
            "--ignored=matching",
        ])
        .output()
        .expect("run git status --ignored");
    assert!(out.status.success());
    let entries = git_engine::parse_porcelain_v2(&out.stdout).expect("parse");
    assert!(
        entries
            .iter()
            .any(|e| e.kind == StatusKind::Ignored && e.path == "build/")
    );
    assert!(
        entries
            .iter()
            .any(|e| e.kind == StatusKind::Ignored && e.path == "trace.log")
    );
}
