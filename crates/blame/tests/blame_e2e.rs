//! 真实 git 临时仓库端到端测试：逐行归属、`-L` 范围、revision、rename、
//! 空文件/缺失/二进制/非仓库/损坏对象错误、工作区未提交行、CRLF/无尾换行、
//! 精确 argv 与参数校验。

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use blame::{
    BlameErrorKind, BlameExecOptions, BlameOptions, CancelToken, blame_argv, blame_file,
    blame_file_with,
};
use common::{TempDir, TestRepo};

const BASE_TS: i64 = 1_700_000_000;

struct Fixture {
    repo: TestRepo,
    c1: String,
    c2: String,
    c3: String,
}

fn build_fixture() -> Fixture {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add demo module",
        &[(
            "src/demo.rs",
            Some("line 1 base\nline 2 base\nline 3 base\nline 4 base\n"),
        )],
    );
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: change line two and append",
        &[(
            "src/demo.rs",
            Some("line 1 base\nline 2 bob change\nline 3 base\nline 4 base\nline 5 bob add\n"),
        )],
    );
    let c3 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS + 120,
        "docs: update line four",
        &[(
            "src/demo.rs",
            Some(
                "line 1 base\nline 2 bob change\nline 3 base\nline 4 alice change\nline 5 bob add\n",
            ),
        )],
    );
    Fixture { repo, c1, c2, c3 }
}

fn head_options() -> BlameOptions {
    BlameOptions::default()
}

#[test]
fn multi_author_multi_commit_blame_attributes_each_line() {
    let fx = build_fixture();
    let result = blame_file(fx.repo.path(), "src/demo.rs", &head_options()).expect("blame");
    assert_eq!(result.len(), 5);
    assert!(!result.is_empty());
    assert_eq!(result.commits.len(), 3);

    let expected = [
        (
            1,
            1,
            fx.c1.as_str(),
            "Alice Zhang",
            BASE_TS,
            "feat: add demo module",
            "line 1 base",
        ),
        (
            2,
            2,
            fx.c2.as_str(),
            "Bob Stone",
            BASE_TS + 60,
            "fix: change line two and append",
            "line 2 bob change",
        ),
        (
            3,
            3,
            fx.c1.as_str(),
            "Alice Zhang",
            BASE_TS,
            "feat: add demo module",
            "line 3 base",
        ),
        (
            4,
            4,
            fx.c3.as_str(),
            "Alice Zhang",
            BASE_TS + 120,
            "docs: update line four",
            "line 4 alice change",
        ),
        (
            5,
            5,
            fx.c2.as_str(),
            "Bob Stone",
            BASE_TS + 60,
            "fix: change line two and append",
            "line 5 bob add",
        ),
    ];
    for (index, (final_line, orig_line, oid, author, time, summary, content)) in
        expected.iter().enumerate()
    {
        let line = &result.lines[index];
        assert_eq!(line.final_line, *final_line);
        assert_eq!(line.orig_line, *orig_line);
        assert_eq!(line.oid, *oid);
        assert_eq!(line.author, *author);
        assert_eq!(line.author_time, *time);
        assert_eq!(line.summary, *summary);
        assert_eq!(line.content, *content);
        assert_eq!(
            line.author_mail.as_deref(),
            Some(if *author == "Alice Zhang" {
                "alice@example.com"
            } else {
                "bob@example.com"
            })
        );
    }

    let commit1 = result.commit(&fx.c1).expect("commit 1 metadata");
    assert_eq!(commit1.author, "Alice Zhang");
    assert_eq!(commit1.author_mail.as_deref(), Some("alice@example.com"));
    assert_eq!(commit1.author_time, BASE_TS);
    assert_eq!(commit1.author_tz.as_deref(), Some("+0000"));
    assert_eq!(commit1.summary, "feat: add demo module");
    assert_eq!(commit1.filename.as_deref(), Some("src/demo.rs"));
    assert_eq!(commit1.committer.as_deref(), Some("Alice Zhang"));
    assert_eq!(commit1.committer_mail.as_deref(), Some("alice@example.com"));
    assert_eq!(commit1.committer_time, Some(BASE_TS));
    assert!(commit1.boundary);
    assert!(commit1.previous.is_none());

    let commit2 = result.commit(&fx.c2).expect("commit 2 metadata");
    assert!(!commit2.boundary);
    assert_eq!(
        commit2.previous.as_ref().map(|prev| prev.oid.as_str()),
        Some(fx.c1.as_str())
    );
    assert_eq!(
        commit2
            .previous
            .as_ref()
            .and_then(|prev| prev.filename.as_deref()),
        Some("src/demo.rs")
    );
}

#[test]
fn line_range_returns_absolute_final_lines_and_clamps_end() {
    let fx = build_fixture();
    let options = BlameOptions::new().line_range(2, 4);
    let result = blame_file(fx.repo.path(), "src/demo.rs", &options).expect("blame range");
    assert_eq!(result.len(), 3);
    assert_eq!(
        result
            .lines
            .iter()
            .map(|line| line.final_line)
            .collect::<Vec<_>>(),
        vec![2, 3, 4]
    );
    assert_eq!(
        result
            .lines
            .iter()
            .map(|line| line.content.as_str())
            .collect::<Vec<_>>(),
        vec!["line 2 bob change", "line 3 base", "line 4 alice change"]
    );
    assert_eq!(result.lines[0].oid, fx.c2);
    assert_eq!(result.lines[2].oid, fx.c3);

    // 单个行范围。
    let single = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().line_range(5, 5),
    )
    .expect("single line");
    assert_eq!(single.len(), 1);
    assert_eq!(single.lines[0].final_line, 5);
    assert_eq!(single.lines[0].content, "line 5 bob add");

    // 结束行超出 EOF 时 git 会截断到文件末尾（实测 git 2.55），不是错误。
    let clamped = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().line_range(4, 999),
    )
    .expect("clamped end");
    assert_eq!(clamped.len(), 2);
    assert_eq!(clamped.lines[0].final_line, 4);
    assert_eq!(clamped.lines[1].final_line, 5);

    // 起始行超过 EOF -> git 报 "file ... has only N lines" -> InvalidRange。
    let err = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().line_range(99, 100),
    )
    .expect_err("start past EOF");
    assert_eq!(err.kind, BlameErrorKind::InvalidRange, "{err:?}");
    assert!(err.stderr.is_some());
}

#[test]
fn invalid_ranges_are_rejected_before_spawn() {
    let fx = build_fixture();
    let missing_git = BlameExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..BlameExecOptions::default()
    };
    let token = CancelToken::new();
    for range in [(0, 2), (2, 0), (3, 2)] {
        let options = BlameOptions::new().line_range(range.0, range.1);
        let err = blame_file(fx.repo.path(), "src/demo.rs", &options).expect_err("invalid range");
        assert_eq!(err.kind, BlameErrorKind::InvalidRange, "range={range:?}");
        let err = blame_file_with(
            fx.repo.path(),
            "src/demo.rs",
            &options,
            &missing_git,
            &token,
        )
        .expect_err("invalid range before spawn");
        assert_eq!(err.kind, BlameErrorKind::InvalidRange, "range={range:?}");
    }
    for range in [(0, 1), (2, 1)] {
        let options = BlameOptions::new().line_range(range.0, range.1);
        assert_eq!(
            blame_argv(fx.repo.path(), "src/demo.rs", &options)
                .expect_err("argv invalid range")
                .kind,
            BlameErrorKind::InvalidRange
        );
    }
}

#[test]
fn revision_limits_blame_to_historical_snapshot() {
    let fx = build_fixture();
    let previous = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().rev("HEAD~1"),
    )
    .expect("blame HEAD~1");
    assert_eq!(previous.len(), 5);
    assert_eq!(previous.lines[3].oid, fx.c1);
    assert_eq!(previous.lines[3].content, "line 4 base");
    assert_eq!(previous.lines[4].oid, fx.c2);
    assert_eq!(previous.lines[4].content, "line 5 bob add");
    assert!(!previous.commits.contains_key(&fx.c3));

    let root = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().rev(&fx.c1),
    )
    .expect("blame root oid");
    assert_eq!(root.len(), 4);
    assert!(root.lines.iter().all(|line| line.oid == fx.c1));
    assert_eq!(root.commits.len(), 1);

    let err = blame_file(
        fx.repo.path(),
        "src/demo.rs",
        &BlameOptions::new().rev("no-such-revision"),
    )
    .expect_err("bad revision");
    assert_eq!(err.kind, BlameErrorKind::InvalidRevision, "{err:?}");
    assert!(err.stderr.is_some());
}

#[test]
fn invalid_revisions_and_paths_are_rejected_before_spawn() {
    let fx = build_fixture();
    let missing_git = BlameExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..BlameExecOptions::default()
    };
    let token = CancelToken::new();
    for rev in ["", "-bad", "bad\0rev"] {
        let options = BlameOptions::new().rev(rev);
        let err = blame_file_with(
            fx.repo.path(),
            "src/demo.rs",
            &options,
            &missing_git,
            &token,
        )
        .expect_err("invalid revision");
        assert_eq!(err.kind, BlameErrorKind::InvalidRevision, "rev={rev:?}");
        assert_eq!(
            blame_argv(fx.repo.path(), "src/demo.rs", &options)
                .expect_err("argv invalid revision")
                .kind,
            BlameErrorKind::InvalidRevision
        );
    }
    for path in [Path::new(""), Path::new("bad\0path")] {
        let err = blame_file_with(fx.repo.path(), path, &head_options(), &missing_git, &token)
            .expect_err("invalid path");
        assert_eq!(err.kind, BlameErrorKind::InvalidPath, "path={path:?}");
        assert_eq!(
            blame_argv(fx.repo.path(), path, &head_options())
                .expect_err("argv invalid path")
                .kind,
            BlameErrorKind::InvalidPath
        );
    }
    assert_eq!(
        blame_argv(Path::new(""), "src/demo.rs", &head_options())
            .expect_err("empty repo")
            .kind,
        BlameErrorKind::InvalidPath
    );
}

#[test]
fn renamed_file_is_followed_and_move_copy_flags_are_optional() {
    let repo = TestRepo::new();
    let original = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add old name",
        &[("src/old name.rs", Some("alpha\nbeta\ngamma\ndelta\n"))],
    );
    fs::rename(
        repo.path().join("src/old name.rs"),
        repo.path().join("src/new name.rs"),
    )
    .expect("rename fixture file");
    repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "refactor: rename file",
        &[],
    );

    // git blame 默认跟随整文件重命名；-M/-C 默认关闭但可按需打开。
    let result = blame_file(repo.path(), "src/new name.rs", &head_options()).expect("blame rename");
    assert_eq!(result.len(), 4);
    assert!(result.lines.iter().all(|line| line.oid == original));
    let commit = result.commit(&original).expect("original commit");
    assert_eq!(commit.filename.as_deref(), Some("src/old name.rs"));
    assert_eq!(commit.summary, "feat: add old name");

    let with_flags = BlameOptions::new().detect_moves(true).detect_copies(true);
    let flagged = blame_file(repo.path(), "src/new name.rs", &with_flags).expect("blame -M -C");
    assert_eq!(flagged.lines, result.lines);
    assert_eq!(flagged.commits, result.commits);
}

#[test]
fn empty_file_returns_no_lines_and_no_commits() {
    let repo = TestRepo::new();
    repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "chore: add empty file",
        &[("empty.txt", Some(""))],
    );
    let result = blame_file(repo.path(), "empty.txt", &head_options()).expect("blame empty");
    assert!(result.is_empty());
    assert!(result.commits.is_empty());
    assert!(
        result
            .commit("0000000000000000000000000000000000000000")
            .is_none()
    );
}

#[test]
fn missing_file_non_repository_and_binary_errors_are_classified() {
    let fx = build_fixture();
    let err = blame_file(fx.repo.path(), "src/nope.rs", &head_options()).expect_err("missing path");
    assert_eq!(err.kind, BlameErrorKind::PathNotFound, "{err:?}");
    assert!(
        err.stderr
            .as_deref()
            .is_some_and(|s| s.contains("no such path"))
    );

    let outside = TempDir::new("not-repo");
    let err = blame_file(outside.path(), "whatever.txt", &head_options()).expect_err("not repo");
    assert_eq!(err.kind, BlameErrorKind::NotARepository, "{err:?}");

    let repo = TestRepo::new();
    repo.commit_bytes(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "chore: add binary file",
        &[("bin.dat", Some(b"\x00\x01\x02\nfoo\n"))],
    );
    let err = blame_file(repo.path(), "bin.dat", &head_options()).expect_err("binary");
    assert_eq!(err.kind, BlameErrorKind::BinaryFile, "{err:?}");
    assert!(err.stderr.is_none());
}

#[test]
fn missing_git_binary_is_classified_as_git_not_found() {
    let fx = build_fixture();
    let token = CancelToken::new();
    let exec = BlameExecOptions {
        git_binary: "bosk-definitely-missing-git-binary".to_owned(),
        ..BlameExecOptions::default()
    };
    let err = blame_file_with(
        fx.repo.path(),
        "src/demo.rs",
        &head_options(),
        &exec,
        &token,
    )
    .expect_err("missing git");
    assert_eq!(err.kind, BlameErrorKind::GitNotFound, "{err:?}");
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
fn corrupt_object_is_classified_as_process_failed_with_stderr() {
    let repo = TestRepo::new();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add file",
        &[("a.txt", Some("one\ntwo\n"))],
    );
    repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: change first line",
        &[("a.txt", Some("one changed\ntwo\n"))],
    );
    // 破坏父提交的 blob：blame 必须读取它以对比行归属，从而触发 git 失败。
    let blob = repo
        .git(&["rev-parse", &format!("{c1}:a.txt")])
        .trim()
        .to_owned();
    let object_path = repo
        .path()
        .join(".git")
        .join("objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    make_writable(&object_path);
    fs::write(&object_path, b"not a zlib stream").expect("corrupt loose object");

    let err = blame_file(repo.path(), "a.txt", &head_options()).expect_err("corrupt object");
    assert_eq!(err.kind, BlameErrorKind::ProcessFailed, "{err:?}");
    assert!(err.stderr.is_some());
}

#[test]
fn uncommitted_working_tree_line_uses_zero_oid_and_not_committed_yet() {
    let repo = TestRepo::new();
    let committed = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add tracked file",
        &[("work.txt", Some("one\n"))],
    );
    fs::write(repo.path().join("work.txt"), "one\ntwo uncommitted\n").expect("modify worktree");
    let result = blame_file(repo.path(), "work.txt", &head_options()).expect("blame dirty");
    assert_eq!(result.len(), 2);
    assert_eq!(result.lines[0].oid, committed);
    assert_eq!(result.lines[0].content, "one");
    let dirty = &result.lines[1];
    assert_eq!(dirty.oid, "0000000000000000000000000000000000000000");
    assert_eq!(dirty.final_line, 2);
    assert_eq!(dirty.orig_line, 2);
    assert_eq!(dirty.author, "Not Committed Yet");
    assert_eq!(dirty.author_mail.as_deref(), Some("not.committed.yet"));
    assert_eq!(dirty.summary, "Version of work.txt from work.txt");
    assert_eq!(dirty.content, "two uncommitted");
    assert!(result.commit(&dirty.oid).is_some());
}

#[test]
fn crlf_tabs_empty_lines_utf8_and_missing_final_newline_are_preserved() {
    let repo = TestRepo::new();
    repo.commit_bytes(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add mixed line endings",
        &[(
            "mixed.txt",
            Some("alpha\r\n\tindent\r\n\r\n中文 emoji 🚀\nlast-no-nl".as_bytes()),
        )],
    );
    let result = blame_file(repo.path(), "mixed.txt", &head_options()).expect("blame mixed");
    assert_eq!(result.len(), 5);
    assert_eq!(result.lines[0].content, "alpha\r");
    assert_eq!(result.lines[1].content, "\tindent\r");
    assert_eq!(result.lines[2].content, "\r");
    assert_eq!(result.lines[3].content, "中文 emoji 🚀");
    assert_eq!(result.lines[4].content, "last-no-nl");
    assert_eq!(
        result
            .lines
            .iter()
            .map(|line| line.final_line)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
}

#[test]
fn argv_is_exact_and_special_paths_and_shell_metacharacters_are_safe() {
    let repo = Path::new("repo path");
    let default = blame_argv(repo, Path::new("src/with space;$(x).rs"), &head_options())
        .expect("default argv");
    assert_eq!(
        default,
        vec![
            "-C".to_owned(),
            "repo path".to_owned(),
            "blame".to_owned(),
            "--line-porcelain".to_owned(),
            "--".to_owned(),
            "src/with space;$(x).rs".to_owned(),
        ]
    );
    assert!(default.iter().all(|arg| arg != "-f" && arg != "--force"));
    assert_eq!(default.iter().filter(|arg| arg.as_str() == "--").count(), 1);

    let full = BlameOptions::new()
        .rev("HEAD~1")
        .line_range(10, 20)
        .detect_moves(true)
        .detect_copies(true);
    let argv = blame_argv(repo, Path::new("-dash;$(x).rs"), &full).expect("full argv");
    assert_eq!(
        argv,
        vec![
            "-C".to_owned(),
            "repo path".to_owned(),
            "blame".to_owned(),
            "--line-porcelain".to_owned(),
            "-L".to_owned(),
            "10,20".to_owned(),
            "-M".to_owned(),
            "-C".to_owned(),
            "HEAD~1".to_owned(),
            "--".to_owned(),
            "-dash;$(x).rs".to_owned(),
        ]
    );
    assert!(argv.iter().all(|arg| arg != "-f" && arg != "--force"));
    let separator = argv
        .iter()
        .position(|arg| arg == "--")
        .expect("-- separator");
    assert_eq!(separator + 2, argv.len());
    assert_eq!(argv[separator - 1], "HEAD~1");
    assert_eq!(argv[separator + 1], "-dash;$(x).rs");

    // 真实执行：含空格/分号/$() 的文件名与以 '-' 开头的文件名都作为单个 argv 传递。
    let repo = TestRepo::new();
    let weird_path = "docs/with space;$(x).md";
    let dash_path = "-dash name.txt";
    let oid = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "docs: add weird paths",
        &[
            (weird_path, Some("special path content\n")),
            (dash_path, Some("dash path content\n")),
        ],
    );
    let weird = blame_file(repo.path(), weird_path, &head_options()).expect("weird path");
    assert_eq!(weird.len(), 1);
    assert_eq!(weird.lines[0].oid, oid);
    assert_eq!(weird.lines[0].content, "special path content");
    let dash = blame_file(repo.path(), dash_path, &head_options()).expect("dash path");
    assert_eq!(dash.len(), 1);
    assert_eq!(dash.lines[0].oid, oid);
    assert_eq!(dash.lines[0].content, "dash path content");

    // 额外确认没有通过 shell 拼接：若经 shell，$(x) 会被展开/分词语法错误。
    let raw = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(blame_argv(repo.path(), weird_path, &head_options()).expect("argv"))
        .output()
        .expect("spawn raw git");
    assert!(raw.status.success());
    assert!(String::from_utf8_lossy(&raw.stdout).contains("\tspecial path content\n"));
}
