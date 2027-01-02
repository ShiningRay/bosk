//! Real git / git-lfs integration tests plus fake git shim failure paths.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use lfs::{
    LFS_POINTER_HEADER, LfsError, LfsOptions, lfs_available, lfs_available_with, lfs_version,
    lfs_version_with, repo_lfs_usage, repo_lfs_usage_with,
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

// Serialize tests that write and spawn fake git scripts: a concurrent fork in
// this process can inherit a writable script fd and make the immediate exec
// fail with ETXTBSY on Linux.
static SCRIPT_SPAWN_LOCK: Mutex<()> = Mutex::new(());

struct TempDir {
    root: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("bosk-lfs-e2e-{tag}-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).expect("create temp root");
        Self { root }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", repo.join("global.gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo(root: &Path) {
    fs::create_dir_all(root).expect("create repo dir");
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.name", "Bosk Test"]);
    run_git(root, &["config", "user.email", "bosk@example.com"]);
}

fn pointer_text(oid: &str, size: u64) -> String {
    format!("{LFS_POINTER_HEADER}\noid sha256:{oid}\nsize {size}\n")
}

fn write_fake_git(tag: &str, unix_body: &str, windows_body: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("bosk-lfs-shim-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create shim dir");
    let (path, temp_path, body) = if cfg!(windows) {
        (
            dir.join("fake-git.cmd"),
            dir.join("fake-git.cmd.tmp"),
            windows_body.replace('\n', "\r\n"),
        )
    } else {
        (
            dir.join("fake-git.sh"),
            dir.join("fake-git.sh.tmp"),
            unix_body.to_owned(),
        )
    };
    // Write to a private temp file, then rename: an executable that is spawned
    // concurrently by another test thread must never be open for writing
    // (Linux ETXTBSY).
    fs::write(&temp_path, body).expect("write fake git");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)).expect("chmod fake git");
    }
    fs::rename(&temp_path, &path).expect("rename fake git");
    (dir, path)
}

#[test]
fn repo_usage_detects_attributes_and_pointer_files_in_real_git_repo() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("usage");
    init_repo(&temp.root);
    fs::write(
        temp.root.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n*.txt text\n",
    )
    .unwrap();
    fs::create_dir_all(temp.root.join("assets/nested")).unwrap();
    fs::write(
        temp.root.join("assets/.gitattributes"),
        "*.psd filter=lfs\n",
    )
    .unwrap();
    fs::write(
        temp.root.join("assets/model.bin"),
        pointer_text(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            12,
        ),
    )
    .unwrap();
    fs::write(
        temp.root.join("assets/nested/art.psd"),
        pointer_text(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            9,
        ),
    )
    .unwrap();
    fs::write(
        temp.root.join("bom.bin"),
        "\u{feff}version https://git-lfs.github.com/spec/v1\r\noid sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc\r\nsize 8\r\n",
    )
    .unwrap();
    fs::write(temp.root.join("plain.txt"), "not lfs\n").unwrap();
    run_git(&temp.root, &["add", ".gitattributes", "assets"]);

    let usage = repo_lfs_usage(&temp.root).expect("scan usage");
    assert_eq!(usage.attributes.len(), 2);
    assert_eq!(
        usage.attributes[0].attributes_file,
        Path::new(".gitattributes")
    );
    assert_eq!(usage.attributes[0].pattern, "*.bin");
    assert_eq!(usage.attributes[0].line_number, 1);
    assert_eq!(
        usage.attributes[1].attributes_file,
        Path::new("assets").join(".gitattributes")
    );
    assert_eq!(usage.attributes[1].pattern, "*.psd");
    assert_eq!(
        usage.pointer_files,
        vec![
            Path::new("assets").join("model.bin"),
            Path::new("assets").join("nested").join("art.psd"),
            PathBuf::from("bom.bin"),
        ]
    );
    assert!(usage.uses_lfs());
    assert_eq!(usage.lfs_installed, lfs_available());
    if usage.lfs_installed {
        let tracked = usage
            .tracked_files
            .as_ref()
            .expect("git lfs ls-files should run in real repo");
        let tracked_paths: Vec<&Path> = tracked.iter().map(|file| file.path.as_path()).collect();
        assert!(
            tracked_paths.contains(&Path::new("assets/model.bin")),
            "tracked files: {tracked:?}"
        );
        assert!(
            tracked_paths.contains(&Path::new("assets/nested/art.psd")),
            "tracked files: {tracked:?}"
        );
        for file in tracked {
            assert!(file.status.is_some(), "git lfs status missing: {file:?}");
        }
        assert!(usage.warning.is_none());
        assert!(usage.install_hint.is_none());
    } else {
        assert!(usage.tracked_files.is_none());
        let warning = usage.warning.as_deref().expect("install warning");
        assert!(warning.contains("Git LFS"));
        assert!(warning.contains("not installed"));
        let hint = usage.install_hint.as_ref().expect("install hint");
        assert_eq!(hint.url, "https://git-lfs.com");
        assert_eq!(hint.command, "git lfs install");
        eprintln!("skip: git lfs not installed; verified warning/install_hint branch only");
    }
}

#[test]
fn repo_without_lfs_has_no_attributes_pointers_or_warning() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("clean");
    init_repo(&temp.root);
    fs::write(
        temp.root.join(".gitattributes"),
        "*.txt text eol=lf\n*.md diff=markdown\n",
    )
    .unwrap();
    fs::create_dir_all(temp.root.join("docs")).unwrap();
    fs::write(temp.root.join("docs/.gitattributes"), "# comment only\n").unwrap();
    fs::write(temp.root.join("docs/readme.md"), "# Hello\n").unwrap();
    fs::write(temp.root.join("plain.bin"), "plain bytes\n").unwrap();
    run_git(&temp.root, &["add", "."]);

    let usage = repo_lfs_usage(&temp.root).expect("scan clean repo");
    assert!(usage.attributes.is_empty());
    assert!(usage.pointer_files.is_empty());
    assert!(!usage.uses_lfs());
    assert!(usage.warning.is_none());
    assert!(usage.install_hint.is_none());
    if usage.lfs_installed {
        assert_eq!(usage.tracked_files.as_deref(), Some(&[][..]));
    } else {
        assert!(usage.tracked_files.is_none());
    }
}

#[test]
fn missing_git_binary_reports_not_installed_for_version_and_usage_hint() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("missing");
    init_repo(&temp.root);
    fs::write(temp.root.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
    fs::write(temp.root.join("data.bin"), pointer_text("cccc", 4)).unwrap();
    let missing = temp.root.join("does-not-exist").join("git");
    let options = LfsOptions::new().with_git_program(missing.clone());

    assert!(!lfs_available_with(&options));
    let error = lfs_version_with(&options).expect_err("missing git must fail");
    assert!(
        matches!(error, LfsError::NotInstalled { ref program, .. } if program.contains("git")),
        "unexpected error: {error:?}"
    );

    let usage = repo_lfs_usage_with(&temp.root, &options).expect("usage with missing git");
    assert!(!usage.lfs_installed);
    assert!(usage.tracked_files.is_none());
    assert_eq!(usage.attributes.len(), 1);
    assert_eq!(usage.pointer_files, vec![PathBuf::from("data.bin")]);
    assert!(usage.warning.as_deref().unwrap().contains("not installed"));
    assert_eq!(
        usage.install_hint.as_ref().unwrap().url,
        "https://git-lfs.com"
    );
}

#[test]
fn forged_empty_path_child() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if std::env::var_os("BOSK_LFS_FORGED_PATH_CHILD").is_none() {
        return;
    }
    match lfs_version() {
        Err(LfsError::NotInstalled { .. }) => {}
        other => panic!("expected NotInstalled under forged empty PATH, got {other:?}"),
    }
}

#[test]
fn forged_empty_path_reports_not_installed_without_panic() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if std::env::var_os("BOSK_LFS_FORGED_PATH_CHILD").is_some() {
        return;
    }
    let temp = TempDir::new("path");
    let empty_bin = temp.root.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let exe = std::env::current_exe().expect("current test exe");
    let output = Command::new(&exe)
        .args(["--exact", "forged_empty_path_child", "--nocapture"])
        .env("PATH", &empty_bin)
        .env("BOSK_LFS_FORGED_PATH_CHILD", "1")
        .output()
        .expect("spawn self with forged PATH");
    assert!(
        output.status.success(),
        "child under forged PATH failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fake_git_shim_parses_version_and_tracked_files_and_reports_missing_lfs() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let temp = TempDir::new("shimrepo");
    init_repo(&temp.root);
    fs::write(temp.root.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();

    let unix_script = r#"#!/bin/sh
if [ "$1" = "-C" ]; then shift 2; fi
mode="$(cat "$FAKE_GIT_MODE_FILE" 2>/dev/null)"
if [ "$mode" = "no-lfs" ]; then
  echo "git: 'lfs' is not a git command. See 'git --help'." >&2
  exit 1
fi
if [ "$1" = "lfs" ] && [ "$2" = "version" ]; then
  echo "git-lfs/3.99.0 (fake; test)"
  exit 0
fi
if [ "$1" = "lfs" ] && [ "$2" = "ls-files" ]; then
  echo "2cf24dba5f * assets/model.bin"
  echo "deadbeef12 - removed/old.bin"
  exit 0
fi
echo "unexpected args: $*" >&2
exit 1
"#;
    let windows_script = r#"@echo off
if "%1"=="-C" goto shiftargs
goto dispatch
:shiftargs
shift
shift
:dispatch
set mode=
if exist "%FAKE_GIT_MODE_FILE%" set /p mode=<"%FAKE_GIT_MODE_FILE%"
if "%mode%"=="no-lfs" goto nolfs
if "%1 %2"=="lfs version" goto version
if "%1 %2"=="lfs ls-files" goto lsfiles
echo unexpected args: %* 1>&2
exit /b 1
:nolfs
echo git: 'lfs' is not a git command. See 'git --help'. 1>&2
exit /b 1
:version
echo git-lfs/3.99.0 (fake; test)
exit /b 0
:lsfiles
echo 2cf24dba5f * assets/model.bin
echo deadbeef12 - removed/old.bin
exit /b 0
"#;
    let (shim_dir, shim) = write_fake_git("both", unix_script, windows_script);
    let mode_file = temp.root.join("mode.txt");
    fs::write(&mode_file, "ok\n").unwrap();
    let options = LfsOptions::new()
        .with_git_program(shim)
        .with_env("FAKE_GIT_MODE_FILE", &mode_file);

    let version = lfs_version_with(&options).expect("fake version");
    assert_eq!(version.version, "3.99.0");
    assert!(version.raw.contains("fake"));

    let usage = repo_lfs_usage_with(&temp.root, &options).expect("usage from shim");
    assert!(usage.lfs_installed);
    assert_eq!(usage.attributes.len(), 1);
    assert_eq!(usage.warning, None);
    let tracked = usage.tracked_files.expect("tracked files");
    assert_eq!(tracked.len(), 2);
    assert_eq!(tracked[0].oid, "2cf24dba5f");
    assert_eq!(tracked[0].status, Some('*'));
    assert_eq!(tracked[0].path, Path::new("assets").join("model.bin"));
    assert_eq!(tracked[1].status, Some('-'));
    assert_eq!(tracked[1].path, Path::new("removed").join("old.bin"));

    fs::write(&mode_file, "no-lfs\n").unwrap();
    let error = lfs_version_with(&options).expect_err("no-lfs shim must fail");
    assert!(
        matches!(error, LfsError::NotInstalled { .. }),
        "unexpected error: {error:?}"
    );
    let usage = repo_lfs_usage_with(&temp.root, &options).expect("usage no-lfs shim");
    assert!(!usage.lfs_installed);
    assert!(usage.tracked_files.is_none());
    assert!(usage.warning.is_some());
    assert!(usage.install_hint.is_some());
    let _ = fs::remove_dir_all(&shim_dir);
}

#[test]
fn real_lfs_version_on_this_host_if_installed() {
    let _guard = SCRIPT_SPAWN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !lfs_available() {
        eprintln!("skip: git lfs not installed on this host");
        return;
    }
    let version = lfs_version().expect("real git lfs version");
    assert!(!version.version.is_empty());
    assert!(version.raw.contains("git-lfs"));
}
