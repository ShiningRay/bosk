//! 真实 git 临时仓库端到端测试：多提交历史顺序与字段、rename/copy/delete 场景、
//! `--follow` 与不带对比、limit 截断、大历史、空仓库/缺失路径/非仓库/非法
//! revision/损坏对象错误、精确 argv 校验、diff-tree 参数计划与合并提交。

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::{TempDir, TestRepo};
use file_history::{
    CancelToken, FileChangeStatus, FileHistoryErrorKind, FileHistoryExecOptions,
    FileHistoryOptions, LOG_FORMAT, file_diff_argv, file_history, file_history_argv,
    file_history_with,
};

const BASE_TS: i64 = 1_700_000_000;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn seq_10() -> String {
    "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n".to_owned()
}

fn author_at(timestamp: i64) -> String {
    format!("{timestamp} +0000")
}

#[test]
fn linear_history_lists_commits_newest_first_with_metadata_and_statuses() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "docs: add guide",
        &[("docs/guide.md", Some("line 1\nline 2\nline 3\n"))],
    );
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "docs: clarify guide",
        &[(
            "docs/guide.md",
            Some("line 1\nline 2 changed\nline 3\nline 4\n"),
        )],
    );
    let c3 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS + 120,
        "docs: polish guide",
        &[(
            "docs/guide.md",
            Some("line 1\nline 2 changed\nline 3 polished\nline 4\n"),
        )],
    );

    let result = file_history(repo.path(), "docs/guide.md", &FileHistoryOptions::default())
        .expect("file history");
    assert!(!result.truncated);
    assert_eq!(result.len(), 3);
    assert!(!result.is_empty());
    assert_eq!(result.commits.len(), 3);

    let expected = [
        (
            c3.as_str(),
            "Alice Zhang",
            BASE_TS + 120,
            "docs: polish guide",
            FileChangeStatus::Modified,
        ),
        (
            c2.as_str(),
            "Bob Stone",
            BASE_TS + 60,
            "docs: clarify guide",
            FileChangeStatus::Modified,
        ),
        (
            c1.as_str(),
            "Alice Zhang",
            BASE_TS,
            "docs: add guide",
            FileChangeStatus::Added,
        ),
    ];
    for (index, (oid, author, timestamp, subject, status)) in expected.iter().enumerate() {
        let commit = &result.commits[index];
        assert_eq!(commit.oid, *oid, "index={index}");
        assert_eq!(commit.author, *author, "index={index}");
        assert_eq!(commit.author_time, *timestamp, "index={index}");
        assert_eq!(commit.committer_time, Some(*timestamp), "index={index}");
        assert_eq!(commit.subject, *subject, "index={index}");
        assert_eq!(commit.status, *status, "index={index}");
        assert_eq!(commit.old_path, None, "index={index}");
        assert_eq!(
            commit.new_path.as_deref(),
            Some("docs/guide.md"),
            "index={index}"
        );
    }

    // revision 过滤：只回溯到指定提交，之后的提交不出现。
    let at_c2 = file_history(
        repo.path(),
        "docs/guide.md",
        &FileHistoryOptions::new().rev(c2.as_str()),
    )
    .expect("history at c2");
    assert_eq!(
        at_c2
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        vec![c2.as_str(), c1.as_str()]
    );
    let at_c1 = file_history(
        repo.path(),
        "docs/guide.md",
        &FileHistoryOptions::new().rev(c1.as_str()),
    )
    .expect("history at c1");
    assert_eq!(at_c1.len(), 1);
    assert_eq!(at_c1.commits[0].oid, c1);
    assert_eq!(at_c1.commits[0].status, FileChangeStatus::Added);
}

#[test]
fn rename_follow_tracks_across_pure_rename_and_rename_with_modification() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add file a",
        &[("src/a.txt", Some(&seq_10()))],
    );
    fs::rename(repo.path().join("src/a.txt"), repo.path().join("src/b.txt"))
        .expect("rename a to b");
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "refactor: rename a to b",
        &[],
    );
    fs::rename(repo.path().join("src/b.txt"), repo.path().join("src/c.txt"))
        .expect("rename b to c");
    let c3 = repo.commit(
        ("Carol Lin", "carol@example.com"),
        BASE_TS + 120,
        "refactor: rename b to c and extend",
        &[(
            "src/c.txt",
            Some("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n"),
        )],
    );

    // 默认 follow=true：跨两次改名完整追踪，新→旧。
    let followed = file_history(repo.path(), "src/c.txt", &FileHistoryOptions::default())
        .expect("followed history");
    assert!(!followed.truncated);
    assert_eq!(followed.len(), 3);
    assert_eq!(
        followed
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        vec![c3.as_str(), c2.as_str(), c1.as_str()]
    );

    let rename_and_modify = &followed.commits[0];
    assert_eq!(rename_and_modify.status, FileChangeStatus::Renamed);
    assert_eq!(rename_and_modify.old_path.as_deref(), Some("src/b.txt"));
    assert_eq!(rename_and_modify.new_path.as_deref(), Some("src/c.txt"));
    assert_eq!(rename_and_modify.author, "Carol Lin");
    assert_eq!(rename_and_modify.author_time, BASE_TS + 120);
    assert_eq!(rename_and_modify.committer_time, Some(BASE_TS + 120));
    assert_eq!(
        rename_and_modify.subject,
        "refactor: rename b to c and extend"
    );

    let pure_rename = &followed.commits[1];
    assert_eq!(pure_rename.status, FileChangeStatus::Renamed);
    assert_eq!(pure_rename.old_path.as_deref(), Some("src/a.txt"));
    assert_eq!(pure_rename.new_path.as_deref(), Some("src/b.txt"));
    assert_eq!(pure_rename.author, "Bob Stone");
    assert_eq!(pure_rename.author_time, BASE_TS + 60);
    assert_eq!(pure_rename.subject, "refactor: rename a to b");

    let original = &followed.commits[2];
    assert_eq!(original.status, FileChangeStatus::Added);
    assert_eq!(original.old_path, None);
    assert_eq!(original.new_path.as_deref(), Some("src/a.txt"));
    assert_eq!(original.subject, "feat: add file a");

    // follow=false：不带 --follow，历史在改名处截止（git 将该提交视为新增 c.txt）。
    let cutoff = file_history(
        repo.path(),
        "src/c.txt",
        &FileHistoryOptions::new().follow(false),
    )
    .expect("no-follow history");
    assert_eq!(cutoff.len(), 1);
    assert_eq!(cutoff.commits[0].oid, c3);
    assert_eq!(cutoff.commits[0].status, FileChangeStatus::Added);
    assert_eq!(cutoff.commits[0].old_path, None);
    assert_eq!(cutoff.commits[0].new_path.as_deref(), Some("src/c.txt"));

    // 从纯改名后的旧路径回溯：git log --follow 对当前已不存在的旧路径返回
    // 改名离开的提交（D src/b.txt）+ 改名前完整历史（a -> b + 初始新增）。
    let at_b = file_history(repo.path(), "src/b.txt", &FileHistoryOptions::default())
        .expect("history at b.txt");
    assert_eq!(
        at_b.commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        vec![c3.as_str(), c2.as_str(), c1.as_str()]
    );
    assert_eq!(at_b.commits[0].status, FileChangeStatus::Deleted);
    assert_eq!(at_b.commits[0].old_path.as_deref(), Some("src/b.txt"));
    assert_eq!(at_b.commits[0].new_path, None);
    assert_eq!(at_b.commits[1].status, FileChangeStatus::Renamed);
    assert_eq!(at_b.commits[1].old_path.as_deref(), Some("src/a.txt"));
    assert_eq!(at_b.commits[1].new_path.as_deref(), Some("src/b.txt"));
    assert_eq!(at_b.commits[2].status, FileChangeStatus::Added);
    assert_eq!(at_b.commits[2].new_path.as_deref(), Some("src/a.txt"));

    // 同一旧路径 follow=false：只看到"被改名离开"的删除与"以该名出现"的新增，
    // 不会追踪到 src/a.txt 的更早历史。
    let at_b_cutoff = file_history(
        repo.path(),
        "src/b.txt",
        &FileHistoryOptions::new().follow(false),
    )
    .expect("no-follow history at b.txt");
    assert_eq!(at_b_cutoff.len(), 2);
    assert_eq!(at_b_cutoff.commits[0].oid, c3);
    assert_eq!(at_b_cutoff.commits[0].status, FileChangeStatus::Deleted);
    assert_eq!(
        at_b_cutoff.commits[0].old_path.as_deref(),
        Some("src/b.txt")
    );
    assert_eq!(at_b_cutoff.commits[0].new_path, None);
    assert_eq!(at_b_cutoff.commits[1].oid, c2);
    assert_eq!(at_b_cutoff.commits[1].status, FileChangeStatus::Added);
    assert_eq!(at_b_cutoff.commits[1].old_path, None);
    assert_eq!(
        at_b_cutoff.commits[1].new_path.as_deref(),
        Some("src/b.txt")
    );
}

#[test]
fn copy_and_delete_scenarios_with_follow() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "docs: add source",
        &[("docs/source.md", Some(&seq_10()))],
    );
    fs::copy(
        repo.path().join("docs/source.md"),
        repo.path().join("docs/copy.md"),
    )
    .expect("copy source to copy");
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "docs: copy source to copy",
        &[],
    );
    let c3 = repo.commit(
        ("Carol Lin", "carol@example.com"),
        BASE_TS + 120,
        "docs: remove copy",
        &[("docs/copy.md", None)],
    );

    // 已删除文件的 follow 历史：删除提交 + 复制提交 + 被复制来源的完整历史。
    let followed = file_history(repo.path(), "docs/copy.md", &FileHistoryOptions::default())
        .expect("deleted copy history");
    assert_eq!(followed.len(), 3);
    assert_eq!(
        followed
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        vec![c3.as_str(), c2.as_str(), c1.as_str()]
    );
    let deleted = &followed.commits[0];
    assert_eq!(deleted.status, FileChangeStatus::Deleted);
    assert_eq!(deleted.old_path.as_deref(), Some("docs/copy.md"));
    assert_eq!(deleted.new_path, None);
    assert_eq!(deleted.subject, "docs: remove copy");
    let copied = &followed.commits[1];
    assert_eq!(copied.status, FileChangeStatus::Copied);
    assert_eq!(copied.old_path.as_deref(), Some("docs/source.md"));
    assert_eq!(copied.new_path.as_deref(), Some("docs/copy.md"));
    assert_eq!(copied.subject, "docs: copy source to copy");
    let source_added = &followed.commits[2];
    assert_eq!(source_added.status, FileChangeStatus::Added);
    assert_eq!(source_added.old_path, None);
    assert_eq!(source_added.new_path.as_deref(), Some("docs/source.md"));
    assert_eq!(source_added.subject, "docs: add source");

    // follow=false：复制提交被 git 视为新增，只到复制为止。
    let cutoff = file_history(
        repo.path(),
        "docs/copy.md",
        &FileHistoryOptions::new().follow(false),
    )
    .expect("no-follow copy history");
    assert_eq!(cutoff.len(), 2);
    assert_eq!(cutoff.commits[0].oid, c3);
    assert_eq!(cutoff.commits[0].status, FileChangeStatus::Deleted);
    assert_eq!(cutoff.commits[1].oid, c2);
    assert_eq!(cutoff.commits[1].status, FileChangeStatus::Added);
    assert_eq!(cutoff.commits[1].new_path.as_deref(), Some("docs/copy.md"));

    // 来源路径自身的文件历史不受复制提交影响。
    let source_history = file_history(
        repo.path(),
        "docs/source.md",
        &FileHistoryOptions::default(),
    )
    .expect("source history");
    assert_eq!(source_history.len(), 1);
    assert_eq!(source_history.commits[0].oid, c1);
    assert_eq!(source_history.commits[0].status, FileChangeStatus::Added);
}

#[test]
fn limit_truncates_and_flags_truncated() {
    let repo = TestRepo::new();
    let mut oids = Vec::new();
    for index in 0..12 {
        let content = format!("{}line {index}\n", "line\n".repeat(index + 1));
        let oid = repo.commit(
            ("Alice Zhang", "alice@example.com"),
            BASE_TS + index as i64 * 60,
            &format!("docs: edit {index}"),
            &[("docs/log.md", Some(content.as_str()))],
        );
        oids.push(oid);
    }
    let expected_oids: Vec<&str> = oids.iter().rev().map(String::as_str).collect();

    let all = file_history(repo.path(), "docs/log.md", &FileHistoryOptions::default())
        .expect("full history");
    assert_eq!(all.len(), 12);
    assert!(!all.truncated);
    assert_eq!(
        all.commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        expected_oids
    );

    let limited = file_history(
        repo.path(),
        "docs/log.md",
        &FileHistoryOptions::new().limit(5),
    )
    .expect("limited history");
    assert_eq!(limited.len(), 5);
    assert!(limited.truncated);
    assert_eq!(
        limited
            .commits
            .iter()
            .map(|commit| commit.oid.as_str())
            .collect::<Vec<_>>(),
        expected_oids[..5]
    );
    assert_eq!(limited.commits[0].subject, "docs: edit 11");

    let single = file_history(
        repo.path(),
        "docs/log.md",
        &FileHistoryOptions::new().limit(1),
    )
    .expect("limit 1");
    assert_eq!(single.len(), 1);
    assert!(single.truncated);
    assert_eq!(single.commits[0].oid, oids[11]);

    // limit 恰好等于总数 / 大于总数都不算截断。
    let exact = file_history(
        repo.path(),
        "docs/log.md",
        &FileHistoryOptions::new().limit(12),
    )
    .expect("exact limit");
    assert_eq!(exact.len(), 12);
    assert!(!exact.truncated);
    let over = file_history(
        repo.path(),
        "docs/log.md",
        &FileHistoryOptions::new().limit(13),
    )
    .expect("over limit");
    assert_eq!(over.len(), 12);
    assert!(!over.truncated);
    assert_eq!(over.commits, all.commits);
}

#[test]
fn large_history_with_limit_is_bounded_and_truncated() {
    let repo = TestRepo::new();
    repo.seed_file_history("big.log", 3_000);
    let limited = file_history(repo.path(), "big.log", &FileHistoryOptions::new().limit(10))
        .expect("limited large history");
    assert_eq!(limited.len(), 10);
    assert!(limited.truncated);
    assert_eq!(limited.commits[0].subject, "commit 2999");
    assert_eq!(limited.commits[0].status, FileChangeStatus::Modified);
    assert_eq!(limited.commits[9].subject, "commit 2990");
    assert!(
        limited
            .commits
            .iter()
            .all(|commit| commit.status == FileChangeStatus::Modified
                || commit.status == FileChangeStatus::Added)
    );
    assert_eq!(limited.commits[9].new_path.as_deref(), Some("big.log"));

    // 不设 limit 时返回全部 3000 条且 truncated=false。
    let full = file_history(repo.path(), "big.log", &FileHistoryOptions::default())
        .expect("full large history");
    assert_eq!(full.len(), 3_000);
    assert!(!full.truncated);
    assert_eq!(full.commits[0].subject, "commit 2999");
    assert_eq!(full.commits[2_999].subject, "commit 0");
    assert_eq!(full.commits[2_999].status, FileChangeStatus::Added);
}

#[test]
fn empty_repo_missing_path_and_error_classification() {
    // 空仓库（尚无提交）：EmptyRepository。
    let empty = TestRepo::new();
    let err = file_history(empty.path(), "a.txt", &FileHistoryOptions::default())
        .expect_err("empty repo");
    assert_eq!(err.kind, FileHistoryErrorKind::EmptyRepository, "{err:?}");
    assert!(
        err.stderr
            .as_deref()
            .is_some_and(|stderr| stderr.contains("does not have any commits yet")),
        "{err:?}"
    );

    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add a",
        &[("a.txt", Some("alpha\n"))],
    );
    let _c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "feat: add b",
        &[("b.txt", Some("beta\n"))],
    );

    // 不存在的路径：git log 退出 0 且无输出 -> PathNotFound。
    let err = file_history(repo.path(), "docs/nope.md", &FileHistoryOptions::default())
        .expect_err("missing path");
    assert_eq!(err.kind, FileHistoryErrorKind::PathNotFound, "{err:?}");
    assert!(err.stderr.is_none());
    assert!(err.message.contains("docs/nope.md"), "{err:?}");

    // 工作区存在但未提交的文件没有历史 -> PathNotFound。
    fs::write(repo.path().join("untracked.txt"), "draft\n").expect("write untracked");
    let err = file_history(repo.path(), "untracked.txt", &FileHistoryOptions::default())
        .expect_err("untracked path");
    assert_eq!(err.kind, FileHistoryErrorKind::PathNotFound, "{err:?}");

    // 选定 revision 下还没有该路径 -> PathNotFound。
    let err = file_history(
        repo.path(),
        "b.txt",
        &FileHistoryOptions::new().rev(c1.as_str()),
    )
    .expect_err("path absent at rev");
    assert_eq!(err.kind, FileHistoryErrorKind::PathNotFound, "{err:?}");

    // 普通目录不是仓库。
    let outside = TempDir::new("not-repo");
    let err = file_history(
        outside.path(),
        "whatever.txt",
        &FileHistoryOptions::default(),
    )
    .expect_err("not a repository");
    assert_eq!(err.kind, FileHistoryErrorKind::NotARepository, "{err:?}");
    assert!(
        err.stderr
            .as_deref()
            .is_some_and(|stderr| stderr.contains("not a git repository")),
        "{err:?}"
    );

    // 不存在的仓库目录。
    let missing_repo = repo.root().join("missing-repo");
    let err = file_history(&missing_repo, "a.txt", &FileHistoryOptions::default())
        .expect_err("missing repository");
    assert_eq!(err.kind, FileHistoryErrorKind::NotARepository, "{err:?}");
    assert!(
        err.stderr
            .as_deref()
            .is_some_and(|stderr| stderr.contains("cannot change to")),
        "{err:?}"
    );

    // 不存在的 revision。
    let err = file_history(
        repo.path(),
        "a.txt",
        &FileHistoryOptions::new().rev("no-such-revision"),
    )
    .expect_err("bad revision");
    assert_eq!(err.kind, FileHistoryErrorKind::InvalidRevision, "{err:?}");
    assert!(
        err.stderr
            .as_deref()
            .is_some_and(|stderr| stderr.contains("bad revision")),
        "{err:?}"
    );
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn make_writable(path: &Path) {
    // Git 在 Windows 上把 loose object 标为只读；测试需要覆盖它以制造损坏。
    let mut perms = fs::metadata(path).expect("object metadata").permissions();
    perms.set_readonly(false);
    fs::set_permissions(path, perms).expect("make loose object writable");
}

#[cfg(unix)]
fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).expect("object metadata").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(path, perms).expect("make loose object writable");
}

#[test]
fn corrupt_commit_object_is_classified_as_process_failed_with_stderr() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add file",
        &[("a.txt", Some("one\n"))],
    );
    repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: change file",
        &[("a.txt", Some("one changed\n"))],
    );
    let object_path = repo
        .path()
        .join(".git")
        .join("objects")
        .join(&c1[..2])
        .join(&c1[2..]);
    make_writable(&object_path);
    fs::write(&object_path, b"not a zlib stream").expect("corrupt loose object");

    let err = file_history(repo.path(), "a.txt", &FileHistoryOptions::default())
        .expect_err("corrupt commit object");
    assert_eq!(err.kind, FileHistoryErrorKind::ProcessFailed, "{err:?}");
    assert!(err.stderr.is_some(), "{err:?}");
}

#[test]
fn argv_is_exact_validated_and_special_paths_are_safe() {
    let repo = Path::new("repo path");
    let special_path = Path::new("src/with space;$(x).rs");

    // 默认 argv 精确断言。
    let default_argv =
        file_history_argv(repo, special_path, &FileHistoryOptions::default()).expect("default");
    let mut expected = strings(&[
        "-C",
        "repo path",
        "-c",
        "core.quotepath=false",
        "log",
        "--follow",
        "--diff-merges=first-parent",
        "--name-status",
        "-M",
    ]);
    expected.push(format!("--format={LOG_FORMAT}"));
    expected.extend(strings(&["--", "src/with space;$(x).rs"]));
    assert_eq!(default_argv, expected);
    assert!(
        default_argv
            .iter()
            .all(|arg| arg != "-f" && arg != "--force")
    );
    assert_eq!(
        default_argv
            .iter()
            .filter(|arg| arg.as_str() == "--")
            .count(),
        1
    );
    let separator = default_argv
        .iter()
        .position(|arg| arg == "--")
        .expect("-- separator");
    assert_eq!(separator + 2, default_argv.len());
    assert_eq!(default_argv[separator + 1], "src/with space;$(x).rs");

    // follow=false + rev + limit 的完整 argv。
    let options = FileHistoryOptions::new()
        .rev("HEAD~1")
        .follow(false)
        .limit(25);
    let argv = file_history_argv(repo, Path::new("-dash;$(x).rs"), &options).expect("full argv");
    let mut expected = strings(&[
        "-C",
        "repo path",
        "-c",
        "core.quotepath=false",
        "log",
        "--diff-merges=first-parent",
        "--name-status",
        "-M",
    ]);
    expected.push(format!("--format={LOG_FORMAT}"));
    expected.extend(strings(&[
        "--max-count=26",
        "HEAD~1",
        "--",
        "-dash;$(x).rs",
    ]));
    assert_eq!(argv, expected);
    assert!(argv.iter().all(|arg| arg != "--follow"));
    assert!(!argv.iter().any(|arg| arg == "-f" || arg == "--force"));
    let separator = argv
        .iter()
        .position(|arg| arg == "--")
        .expect("-- separator");
    assert_eq!(separator + 2, argv.len());
    assert_eq!(argv[separator - 1], "HEAD~1");
    assert_eq!(argv[separator + 1], "-dash;$(x).rs");

    // 参数校验在 spawn 前完成：用缺失的 git 二进制证明没有尝试启动进程。
    let repo_dir = TestRepo::new();
    let missing_git = FileHistoryExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..FileHistoryExecOptions::default()
    };
    let token = CancelToken::new();
    for rev in ["", "-bad", "bad\0rev"] {
        let options = FileHistoryOptions::new().rev(rev);
        let err = file_history_with(
            repo_dir.path(),
            "docs/guide.md",
            &options,
            &missing_git,
            &token,
        )
        .expect_err("invalid revision");
        assert_eq!(
            err.kind,
            FileHistoryErrorKind::InvalidRevision,
            "rev={rev:?}"
        );
        assert_eq!(
            file_history_argv(repo_dir.path(), "docs/guide.md", &options)
                .expect_err("argv invalid revision")
                .kind,
            FileHistoryErrorKind::InvalidRevision
        );
    }
    for path in [Path::new(""), Path::new("bad\0path")] {
        let err = file_history_with(
            repo_dir.path(),
            path,
            &FileHistoryOptions::default(),
            &missing_git,
            &token,
        )
        .expect_err("invalid path");
        assert_eq!(err.kind, FileHistoryErrorKind::InvalidPath, "path={path:?}");
        assert_eq!(
            file_history_argv(repo_dir.path(), path, &FileHistoryOptions::default())
                .expect_err("argv invalid path")
                .kind,
            FileHistoryErrorKind::InvalidPath
        );
    }
    assert_eq!(
        file_history_argv(
            Path::new(""),
            "docs/guide.md",
            &FileHistoryOptions::default()
        )
        .expect_err("empty repo")
        .kind,
        FileHistoryErrorKind::InvalidPath
    );
    for limit in [0, usize::MAX] {
        let options = FileHistoryOptions::new().limit(limit);
        let err = file_history_with(
            repo_dir.path(),
            "docs/guide.md",
            &options,
            &missing_git,
            &token,
        )
        .expect_err("invalid limit");
        assert_eq!(
            err.kind,
            FileHistoryErrorKind::InvalidOptions,
            "limit={limit}"
        );
        assert_eq!(
            file_history_argv(repo_dir.path(), "docs/guide.md", &options)
                .expect_err("argv invalid limit")
                .kind,
            FileHistoryErrorKind::InvalidOptions
        );
    }
    let err = file_history_with(
        repo_dir.path(),
        "docs/guide.md",
        &FileHistoryOptions::default(),
        &missing_git,
        &token,
    )
    .expect_err("missing git binary");
    assert_eq!(err.kind, FileHistoryErrorKind::GitNotFound, "{err:?}");

    // 真实执行：含空格/分号/$()、'-' 开头与中文路径都作为单个 argv 传递。
    let actual = TestRepo::new();
    let weird_path = "docs/with space;$(x).md";
    let dash_path = "-dash name.txt";
    let unicode_path = "文档/中文 文件.md";
    let oid = actual.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "docs: add weird paths",
        &[
            (weird_path, Some("special path content\n")),
            (dash_path, Some("dash path content\n")),
            (unicode_path, Some("中文内容\n")),
        ],
    );
    for path in [weird_path, dash_path, unicode_path] {
        let history = file_history(actual.path(), path, &FileHistoryOptions::default())
            .unwrap_or_else(|err| panic!("history for {path:?}: {err}"));
        assert_eq!(history.len(), 1, "path={path:?}");
        assert_eq!(history.commits[0].oid, oid, "path={path:?}");
        assert_eq!(history.commits[0].status, FileChangeStatus::Added);
        assert_eq!(history.commits[0].new_path.as_deref(), Some(path));
    }

    // 直接用生成的 argv 执行原始 git（若经 shell，$(x) 会被展开/分词）。
    let raw = Command::new("git")
        .arg("-C")
        .arg(actual.path())
        .args(
            file_history_argv(actual.path(), weird_path, &FileHistoryOptions::default())
                .expect("argv"),
        )
        .output()
        .expect("spawn raw git");
    assert!(
        raw.status.success(),
        "raw git failed: {}",
        String::from_utf8_lossy(&raw.stderr)
    );
    assert_eq!(raw.stdout.first(), Some(&0x1e));
    let stdout = String::from_utf8_lossy(&raw.stdout);
    assert!(stdout.contains("docs: add weird paths"), "{stdout:?}");
    assert!(stdout.contains(weird_path), "{stdout:?}");
    assert!(stdout.contains(&oid), "{stdout:?}");
}

#[test]
fn diff_tree_argv_is_exact_and_produces_real_patches() {
    let repo_path = Path::new("repo path");
    let argv = file_diff_argv(repo_path, "abc123", Path::new("src/with space;$(x).rs"))
        .expect("diff argv");
    let expected = strings(&[
        "-C",
        "repo path",
        "-c",
        "core.quotepath=false",
        "diff-tree",
        "--no-commit-id",
        "--patch",
        "--root",
        "--diff-merges=first-parent",
        "-M",
        "abc123",
        "--",
        "src/with space;$(x).rs",
    ]);
    assert_eq!(argv, expected);
    assert!(argv.iter().all(|arg| arg != "-f" && arg != "--force"));
    assert_eq!(argv.iter().filter(|arg| arg.as_str() == "--").count(), 1);
    let separator = argv
        .iter()
        .position(|arg| arg == "--")
        .expect("-- separator");
    assert_eq!(separator + 2, argv.len());
    assert_eq!(argv[separator - 1], "abc123");
    assert_eq!(argv[separator + 1], "src/with space;$(x).rs");

    // 非法输入在 spawn 前拒绝（不访问文件系统）。
    for commit in ["", "-bad", "x\0y"] {
        let err = file_diff_argv(repo_path, commit, "a.txt").expect_err("bad commit");
        assert_eq!(
            err.kind,
            FileHistoryErrorKind::InvalidRevision,
            "commit={commit:?}"
        );
    }
    for path in [Path::new(""), Path::new("bad\0path")] {
        let err = file_diff_argv(repo_path, "abc123", path).expect_err("bad path");
        assert_eq!(err.kind, FileHistoryErrorKind::InvalidPath, "path={path:?}");
    }
    assert_eq!(
        file_diff_argv(Path::new(""), "abc123", "a.txt")
            .expect_err("empty repo")
            .kind,
        FileHistoryErrorKind::InvalidPath
    );

    // 真实仓库执行：根提交、普通提交与带空格路径。
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add notes",
        &[("notes file.txt", Some("alpha\nbeta\ngamma\n"))],
    );
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: update beta",
        &[("notes file.txt", Some("alpha\nbeta changed\ngamma\n"))],
    );
    let run_diff = |commit: &str, path: &str| -> String {
        let argv = file_diff_argv(repo.path(), commit, path).expect("diff argv");
        let output = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(argv)
            .output()
            .expect("spawn git diff-tree");
        assert!(
            output.status.success(),
            "diff-tree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let root_patch = run_diff(&c1, "notes file.txt");
    assert!(root_patch.contains("new file mode"), "{root_patch:?}");
    assert!(root_patch.contains("+alpha"), "{root_patch:?}");
    assert!(root_patch.contains("+beta"), "{root_patch:?}");
    assert!(root_patch.contains("notes file.txt"), "{root_patch:?}");

    let patch = run_diff(&c2, "notes file.txt");
    assert!(patch.contains("-beta"), "{patch:?}");
    assert!(patch.contains("+beta changed"), "{patch:?}");
    assert!(patch.contains("notes file.txt"), "{patch:?}");
}

#[test]
fn merge_commit_is_reported_once_with_first_parent_status() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add merge file",
        &[("merge.txt", Some("line1\nline2\nline3\nline4\nline5\n"))],
    );

    repo.git(&["checkout", "-q", "-b", "feature"]);
    let feature_commit = repo.commit(
        ("Feature Dev", "feature@example.com"),
        BASE_TS + 60,
        "feat: prepend feature line",
        &[(
            "merge.txt",
            Some("feature-top\nline1\nline2\nline3\nline4\nline5\n"),
        )],
    );
    repo.git(&["checkout", "-q", "main"]);
    let main_commit = repo.commit(
        ("Main Dev", "main@example.com"),
        BASE_TS + 120,
        "feat: append main line",
        &[(
            "merge.txt",
            Some("line1\nline2\nline3\nline4\nline5\nmain-bottom\n"),
        )],
    );
    let merge_ts = BASE_TS + 180;
    let date = author_at(merge_ts);
    let merge_output = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["merge", "--no-edit", "feature"])
        .env("GIT_AUTHOR_NAME", "Merge Bot")
        .env("GIT_AUTHOR_EMAIL", "merge@example.com")
        .env("GIT_COMMITTER_NAME", "Merge Bot")
        .env("GIT_COMMITTER_EMAIL", "merge@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .expect("spawn git merge");
    assert!(
        merge_output.status.success(),
        "git merge failed: {}\n{}",
        String::from_utf8_lossy(&merge_output.stdout),
        String::from_utf8_lossy(&merge_output.stderr)
    );
    let merge_commit = repo.head();

    let history = file_history(repo.path(), "merge.txt", &FileHistoryOptions::default())
        .expect("merge history");
    let merge_entries: Vec<_> = history
        .commits
        .iter()
        .filter(|commit| commit.oid == merge_commit)
        .collect();
    assert_eq!(
        merge_entries.len(),
        1,
        "merge commit must appear exactly once"
    );
    let merge_entry = merge_entries[0];
    assert_eq!(merge_entry.status, FileChangeStatus::Modified);
    assert_eq!(merge_entry.old_path, None);
    assert_eq!(merge_entry.new_path.as_deref(), Some("merge.txt"));
    assert_eq!(merge_entry.author, "Merge Bot");
    assert_eq!(merge_entry.subject, "Merge branch 'feature'");
    assert_eq!(history.len(), 4);
    assert!(
        history
            .commits
            .iter()
            .any(|commit| commit.oid == feature_commit)
    );
    assert!(
        history
            .commits
            .iter()
            .any(|commit| commit.oid == main_commit)
    );
    assert!(history.commits.iter().any(|commit| commit.oid == c1));

    // diff-tree 参数计划对合并提交输出相对第一父提交的一份补丁。
    let argv = file_diff_argv(repo.path(), &merge_commit, "merge.txt").expect("merge diff argv");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(argv)
        .output()
        .expect("spawn git diff-tree");
    assert!(output.status.success());
    let patch = String::from_utf8_lossy(&output.stdout);
    assert!(patch.contains("+feature-top"), "{patch:?}");
    assert!(!patch.contains("main-bottom"), "{patch:?}");
}

#[test]
fn options_defaults_and_builders() {
    let defaults = FileHistoryOptions::default();
    assert_eq!(defaults.rev, None);
    assert!(defaults.follow);
    assert_eq!(defaults.limit, None);
    assert_eq!(FileHistoryOptions::new(), defaults);

    let options = FileHistoryOptions::new().rev("HEAD").follow(false).limit(7);
    assert_eq!(options.rev.as_deref(), Some("HEAD"));
    assert!(!options.follow);
    assert_eq!(options.limit, Some(7));
    assert!(options.validate().is_ok());
    assert!(FileHistoryOptions::new().limit(0).validate().is_err());
    assert!(FileHistoryOptions::new().rev("-x").validate().is_err());
}
