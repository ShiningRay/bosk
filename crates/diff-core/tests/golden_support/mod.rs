//! Support library for the 500+ staging golden fixtures (issue #23).
//!
//! Everything here talks to real `git` in a throwaway repository. Expected
//! index contents are built independently from the engine: the test model
//! reconstructs the post-image from the baseline bytes plus the selected diff
//! lines, hashes that content, materialises a temporary git index, and lets
//! native `git diff --cached` render the golden diff. The tested engine output
//! is then compared against both `git ls-files -s` and `git diff --cached`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One index entry as reported by `git ls-files -s`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub mode: u32,
    pub sha: String,
    pub stage: u32,
}

/// Expected index entry (stage is always 0 in our fixtures).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedEntry {
    pub mode: u32,
    pub sha: String,
}

pub type ExpectedIndex = BTreeMap<String, ExpectedEntry>;

/// Baseline file definition used to build a scenario commit.
#[derive(Clone, Debug)]
pub struct FileSpec {
    pub path: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

impl FileSpec {
    pub fn regular(path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            content: content.into(),
            mode: 0o100644,
        }
    }

    pub fn executable(path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            content: content.into(),
            mode: 0o100755,
        }
    }

    pub fn special(path: impl Into<String>, mode: u32, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            content: payload.into(),
            mode,
        }
    }
}

/// Reconciled baseline state after `Repo::setup_baseline`.
#[derive(Clone, Debug)]
pub struct Baseline {
    pub entries: BTreeMap<String, IndexEntry>,
    pub contents: BTreeMap<String, Vec<u8>>,
    pub index_bytes: Vec<u8>,
}

impl Baseline {
    pub fn expected_index(&self) -> ExpectedIndex {
        self.entries
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    ExpectedEntry {
                        mode: entry.mode,
                        sha: entry.sha.clone(),
                    },
                )
            })
            .collect()
    }

    pub fn blob(&self, path: &str) -> Result<&[u8], String> {
        self.contents
            .get(path)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("baseline path {path:?} has no blob content"))
    }
}

pub struct Repo {
    dir: tempfile::TempDir,
    root_commit: String,
    blob_cache: HashMap<Vec<u8>, String>,
    golden_cache: HashMap<String, String>,
    oracle_index_path: PathBuf,
    empty_global_config: PathBuf,
}

impl Repo {
    pub fn init() -> Result<Self, String> {
        let dir = tempfile::tempdir().map_err(|e| format!("create tempdir: {e}"))?;
        let oracle_index_path = dir.path().join(".git").join("bosk-oracle-index");
        let empty_global_config = dir.path().join(".git").join("bosk-empty-gitconfig");
        let mut repo = Self {
            dir,
            root_commit: String::new(),
            blob_cache: HashMap::new(),
            golden_cache: HashMap::new(),
            oracle_index_path,
            empty_global_config,
        };
        repo.git_str(&["init", "-q", "-b", "main"])?;
        repo.git_str(&["config", "user.email", "bosk-golden@example.com"])?;
        repo.git_str(&["config", "user.name", "Bosk Golden"])?;
        repo.git_str(&["config", "core.autocrlf", "false"])?;
        repo.git_str(&["config", "core.quotepath", "false"])?;
        repo.git_str(&["config", "core.symlinks", "false"])?;
        repo.git_str(&["config", "commit.gpgsign", "false"])?;
        repo.git_str(&["config", "core.abbrev", "7"])?;
        fs::write(&repo.empty_global_config, b"")
            .map_err(|e| format!("write empty config: {e}"))?;
        repo.git_str(&["commit", "--allow-empty", "-q", "-m", "root"])?;
        repo.root_commit = repo.git_str(&["rev-parse", "HEAD"])?.trim().to_string();
        Ok(repo)
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run_git(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        extra_env: &[(&str, &str)],
    ) -> Result<Vec<u8>, String> {
        self.run_git_in(self.path(), args, input, extra_env)
    }

    fn run_git_in(
        &self,
        dir: &Path,
        args: &[&str],
        input: Option<&[u8]>,
        extra_env: &[(&str, &str)],
    ) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.empty_global_config)
            .args(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn git {}: {e}", args.join(" ")))?;
        let write_result = if let Some(data) = input {
            match child.stdin.take() {
                Some(mut stdin) => {
                    let result = stdin.write_all(data);
                    drop(stdin);
                    result
                }
                None => Ok(()),
            }
        } else {
            Ok(())
        };
        let output = child
            .wait_with_output()
            .map_err(|e| format!("wait git {}: {e}", args.join(" ")))?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed (exit {:?}):\n{}",
                args.join(" "),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        if let Err(err) = write_result {
            return Err(format!("write stdin to git {}: {err}", args.join(" ")));
        }
        Ok(output.stdout)
    }

    fn git_in_str(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        let bytes = self.run_git_in(dir, args, None, &[])?;
        String::from_utf8(bytes)
            .map_err(|e| format!("git {} in {} stdout not UTF-8: {e}", args.join(" "), dir.display()))
    }

    pub fn git_str(&self, args: &[&str]) -> Result<String, String> {
        let bytes = self.run_git(args, None, &[])?;
        String::from_utf8(bytes).map_err(|e| format!("git {} stdout not UTF-8: {e}", args.join(" ")))
    }

    pub fn git_str_stdin(&self, args: &[&str], input: &[u8]) -> Result<String, String> {
        let bytes = self.run_git(args, Some(input), &[])?;
        String::from_utf8(bytes).map_err(|e| format!("git {} stdout not UTF-8: {e}", args.join(" ")))
    }

    pub fn git_bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        self.run_git(args, None, &[])
    }

    pub fn blob_sha(&mut self, content: &[u8]) -> Result<String, String> {
        if let Some(sha) = self.blob_cache.get(content) {
            return Ok(sha.clone());
        }
        let sha = self
            .git_str_stdin(&["hash-object", "-w", "--stdin"], content)?
            .trim()
            .to_string();
        self.blob_cache.insert(content.to_vec(), sha.clone());
        Ok(sha)
    }

    fn clean_worktree(&self) -> Result<(), String> {
        for entry in fs::read_dir(self.path()).map_err(|e| format!("read repo dir: {e}"))? {
            let entry = entry.map_err(|e| format!("read repo dir entry: {e}"))?;
            let name = entry.file_name();
            if name == ".git" {
                continue;
            }
            remove_path(&entry.path())?;
        }
        Ok(())
    }

    /// Build a fresh baseline commit on top of the empty root commit and leave
    /// the index at that commit. The worktree is left clean (empty).
    pub fn setup_baseline(&mut self, files: &[FileSpec]) -> Result<Baseline, String> {
        self.clean_worktree()?;
        let root = self.root_commit.clone();
        self.git_str(&["reset", "--hard", "-q", &root])?;
        self.golden_cache.clear();

        let mut entries = BTreeMap::new();
        let mut contents = BTreeMap::new();
        for spec in files {
            let sha = if spec.mode == 0o160000 {
                String::from_utf8(spec.content.clone())
                    .map_err(|e| format!("gitlink sha is not UTF-8: {e}"))?
                    .trim()
                    .to_string()
            } else {
                self.blob_sha(&spec.content)?
            };
            entries.insert(
                spec.path.clone(),
                IndexEntry {
                    mode: spec.mode,
                    sha,
                    stage: 0,
                },
            );
            if spec.mode != 0o160000 {
                contents.insert(spec.path.clone(), spec.content.clone());
            }
        }
        if entries.is_empty() {
            return Err("scenario baseline must contain at least one file".to_string());
        }

        let mut index_info = String::new();
        for (path, entry) in &entries {
            index_info.push_str(&format!("{:o} {} 0\t{}\n", entry.mode, entry.sha, path));
        }
        self.git_str_stdin(&["update-index", "--index-info"], index_info.as_bytes())?;
        self.git_str(&["commit", "-q", "-m", "baseline"])?;
        let index_bytes = fs::read(self.path().join(".git").join("index"))
            .map_err(|e| format!("read baseline index: {e}"))?;
        Ok(Baseline {
            entries,
            contents,
            index_bytes,
        })
    }

    /// Write every regular baseline blob to the worktree. Symlink and gitlink
    /// entries are index-only in these fixtures.
    pub fn materialize_regular(&self, baseline: &Baseline) -> Result<(), String> {
        for (path, entry) in &baseline.entries {
            if entry.mode & 0o170000 == 0o100000 {
                let content = baseline.blob(path)?;
                self.write_worktree_file(path, content)?;
            }
        }
        Ok(())
    }

    pub fn write_worktree_file(&self, rel: &str, content: &[u8]) -> Result<(), String> {
        let full = self.path().join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir for {rel:?}: {e}"))?;
        }
        fs::write(&full, content).map_err(|e| format!("write worktree file {rel:?}: {e}"))
    }

    pub fn remove_worktree_path(&self, rel: &str) -> Result<(), String> {
        remove_path(&self.path().join(rel))
    }

    pub fn rename_worktree_path(&self, from: &str, to: &str) -> Result<(), String> {
        let dst = self.path().join(to);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create rename dir for {to:?}: {e}"))?;
        }
        fs::rename(self.path().join(from), dst)
            .map_err(|e| format!("rename worktree {from:?} -> {to:?}: {e}"))
    }

    pub fn reset_index_to_head(&self) -> Result<(), String> {
        self.git_bytes(&["read-tree", "HEAD"]).map(|_| ())
    }

    pub fn apply_cached_patch(&self, patch: &[u8]) -> Result<(), String> {
        self.run_git(
            &[
                "-c",
                "core.autocrlf=false",
                "apply",
                "--cached",
                "--whitespace=nowarn",
                "-",
            ],
            Some(patch),
            &[],
        )
        .map(|_| ())
    }

    pub fn add_intent_to_add(&self, path: &str) -> Result<(), String> {
        self.git_bytes(&["add", "-N", "--", path]).map(|_| ())
    }

    pub fn add_all(&self) -> Result<(), String> {
        self.git_bytes(&["add", "-A"]).map(|_| ())
    }

    pub fn chmod_index_plus_x(&self, path: &str) -> Result<(), String> {
        self.git_bytes(&["update-index", "--chmod=+x", "--", path])
            .map(|_| ())
    }

    /// Create a nested git repository at `rel_path`, commit `file_name`, then
    /// leave an uncommitted modification so the superproject sees a dirty
    /// submodule. Returns the nested HEAD commit id.
    pub fn create_dirty_submodule(
        &self,
        rel_path: &str,
        file_name: &str,
        content: &[u8],
        dirty_content: &[u8],
    ) -> Result<String, String> {
        let sub = self.path().join(rel_path);
        fs::create_dir_all(&sub)
            .map_err(|e| format!("create submodule dir {}: {e}", sub.display()))?;
        self.git_in_str(&sub, &["init", "-q", "-b", "main"])?;
        self.git_in_str(&sub, &["config", "user.email", "bosk-sub@example.com"])?;
        self.git_in_str(&sub, &["config", "user.name", "Bosk Sub"])?;
        self.git_in_str(&sub, &["config", "core.autocrlf", "false"])?;
        self.git_in_str(&sub, &["config", "commit.gpgsign", "false"])?;
        fs::write(sub.join(file_name), content)
            .map_err(|e| format!("write nested file: {e}"))?;
        self.git_in_str(&sub, &["add", "-A"])?;
        self.git_in_str(&sub, &["commit", "-q", "-m", "nested baseline"])?;
        let head = self
            .git_in_str(&sub, &["rev-parse", "HEAD"])?
            .trim()
            .to_string();
        fs::write(sub.join(file_name), dirty_content)
            .map_err(|e| format!("dirty nested file: {e}"))?;
        Ok(head)
    }

    /// Point the superproject baseline commit at `commit_sha` for a gitlink
    /// path, keeping the existing worktree (nested repo) intact.
    pub fn amend_baseline_gitlink(
        &mut self,
        baseline: &mut Baseline,
        path: &str,
        commit_sha: &str,
    ) -> Result<(), String> {
        let cacheinfo = format!("160000,{commit_sha},{path}");
        self.git_str(&["update-index", "--cacheinfo", &cacheinfo])?;
        self.git_str(&["commit", "--amend", "-q", "-m", "baseline"])?;
        let entry = baseline
            .entries
            .get_mut(path)
            .ok_or_else(|| format!("baseline missing gitlink {path:?}"))?;
        entry.sha = commit_sha.to_string();
        baseline.contents.remove(path);
        baseline.index_bytes = fs::read(self.path().join(".git").join("index"))
            .map_err(|e| format!("read amended baseline index: {e}"))?;
        self.golden_cache.clear();
        Ok(())
    }

    pub fn update_index_info(&self, lines: &str) -> Result<(), String> {
        self.git_str_stdin(&["update-index", "--index-info"], lines.as_bytes())
            .map(|_| ())
    }

    fn diff_args(cached: bool) -> Vec<&'static str> {
        let mut args = vec![
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.quotepath=false",
            "-c",
            "core.abbrev=7",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "-c",
            "color.ui=false",
            "diff",
        ];
        if cached {
            args.push("--cached");
        }
        args.extend(["-M", "--no-ext-diff", "--no-color"]);
        args
    }

    pub fn cached_diff_bytes(&self) -> Result<Vec<u8>, String> {
        self.git_bytes(&Self::diff_args(true))
    }

    pub fn cached_diff_str(&self) -> Result<String, String> {
        let bytes = self.cached_diff_bytes()?;
        String::from_utf8(bytes).map_err(|e| format!("cached diff is not UTF-8: {e}"))
    }

    pub fn unstaged_diff_bytes(&self) -> Result<Vec<u8>, String> {
        self.git_bytes(&Self::diff_args(false))
    }

    pub fn unstaged_diff_str(&self) -> Result<String, String> {
        let bytes = self.unstaged_diff_bytes()?;
        String::from_utf8(bytes).map_err(|e| format!("unstaged diff is not UTF-8: {e}"))
    }

    pub fn ls_files_entries(&self) -> Result<BTreeMap<String, IndexEntry>, String> {
        let bytes = self.git_bytes(&["ls-files", "-s", "-z"])?;
        let mut entries = BTreeMap::new();
        for raw in bytes.split(|b| *b == 0) {
            if raw.is_empty() {
                continue;
            }
            let tab = raw
                .iter()
                .position(|b| *b == b'\t')
                .ok_or_else(|| format!("malformed ls-files entry: {raw:?}"))?;
            let head = std::str::from_utf8(&raw[..tab])
                .map_err(|e| format!("ls-files header utf8: {e}"))?;
            let path = String::from_utf8(raw[tab + 1..].to_vec())
                .map_err(|e| format!("ls-files path utf8: {e}"))?;
            let mut parts = head.split_whitespace();
            let mode_text = parts.next().ok_or("missing ls-files mode")?;
            let sha = parts.next().ok_or("missing ls-files sha")?.to_string();
            let stage_text = parts.next().ok_or("missing ls-files stage")?;
            let mode = u32::from_str_radix(mode_text, 8)
                .map_err(|e| format!("bad ls-files mode {mode_text:?}: {e}"))?;
            let stage: u32 = stage_text
                .parse()
                .map_err(|e| format!("bad ls-files stage {stage_text:?}: {e}"))?;
            entries.insert(
                path,
                IndexEntry {
                    mode,
                    sha,
                    stage,
                },
            );
        }
        Ok(entries)
    }

    fn oracle_index_info(&self, baseline: &Baseline, expected: &ExpectedIndex) -> String {
        let mut lines = String::new();
        for (path, entry) in expected {
            let unchanged = baseline.entries.get(path).is_some_and(|base| {
                base.mode == entry.mode && base.sha == entry.sha && base.stage == 0
            });
            if !unchanged {
                lines.push_str(&format!("{:o} {} 0\t{}\n", entry.mode, entry.sha, path));
            }
        }
        for path in baseline.entries.keys() {
            if !expected.contains_key(path) {
                lines.push_str(&format!(
                    "0 0000000000000000000000000000000000000000\t{}\n",
                    path
                ));
            }
        }
        lines
    }

    fn expected_cache_key(&self, expected: &ExpectedIndex) -> String {
        let mut key = String::new();
        for (path, entry) in expected {
            key.push_str(path);
            key.push('\0');
            key.push_str(&format!("{:o}", entry.mode));
            key.push('\0');
            key.push_str(&entry.sha);
            key.push('\n');
        }
        key
    }

    /// Render the expected `git diff --cached` by materialising a temporary
    /// index from the independently computed expected index map.
    pub fn oracle_cached_diff(
        &mut self,
        baseline: &Baseline,
        expected: &ExpectedIndex,
    ) -> Result<String, String> {
        if expected == &baseline.expected_index() {
            return Ok(String::new());
        }
        let key = self.expected_cache_key(expected);
        if let Some(diff) = self.golden_cache.get(&key) {
            return Ok(diff.clone());
        }
        fs::write(&self.oracle_index_path, &baseline.index_bytes)
            .map_err(|e| format!("write oracle index: {e}"))?;
        let lock_path = PathBuf::from(format!("{}.lock", self.oracle_index_path.display()));
        let _ = fs::remove_file(&lock_path);
        let index_info = self.oracle_index_info(baseline, expected);
        let index_env = self
            .oracle_index_path
            .to_str()
            .ok_or("oracle index path is not UTF-8")?
            .to_string();
        if !index_info.is_empty() {
            self.run_git(
                &["update-index", "--index-info"],
                Some(index_info.as_bytes()),
                &[("GIT_INDEX_FILE", &index_env)],
            )?;
        }
        let diff_args = Self::diff_args(true);
        let bytes = self.run_git(&diff_args, None, &[("GIT_INDEX_FILE", &index_env)])?;
        let diff = String::from_utf8(bytes)
            .map_err(|e| format!("oracle cached diff is not UTF-8: {e}"))?;
        self.golden_cache.insert(key, diff.clone());
        Ok(diff)
    }

    pub fn verify_golden(
        &mut self,
        baseline: &Baseline,
        expected: &ExpectedIndex,
    ) -> Result<(), String> {
        let actual_entries = self.ls_files_entries()?;
        let expected_entries: BTreeMap<String, IndexEntry> = expected
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    IndexEntry {
                        mode: entry.mode,
                        sha: entry.sha.clone(),
                        stage: 0,
                    },
                )
            })
            .collect();
        if actual_entries != expected_entries {
            return Err(describe_index_mismatch(&expected_entries, &actual_entries));
        }
        let actual_diff = self.cached_diff_str()?;
        let expected_diff = self.oracle_cached_diff(baseline, expected)?;
        if actual_diff != expected_diff {
            return Err(format!(
                "git diff --cached mismatch\n--- expected ---\n{}\n--- actual ---\n{}",
                visible(&expected_diff),
                visible(&actual_diff)
            ));
        }
        Ok(())
    }
}

fn visible(text: &str) -> String {
    if text.is_empty() {
        "<empty>".to_string()
    } else {
        text.to_string()
    }
}

fn describe_index_mismatch(
    expected: &BTreeMap<String, IndexEntry>,
    actual: &BTreeMap<String, IndexEntry>,
) -> String {
    let mut paths: Vec<&String> = expected.keys().chain(actual.keys()).collect();
    paths.sort();
    paths.dedup();
    let mut out = String::from("git ls-files -s mismatch\n");
    for path in paths {
        let exp = expected.get(path);
        let act = actual.get(path);
        if exp != act {
            out.push_str(&format!(
                "  {path}:\n    expected: {}\n    actual:   {}\n",
                format_entry(exp),
                format_entry(act)
            ));
        }
    }
    out
}

fn format_entry(entry: Option<&IndexEntry>) -> String {
    match entry {
        Some(e) => format!("{:o} {} stage={}", e.mode, e.sha, e.stage),
        None => "<absent>".to_string(),
    }
}

pub fn remove_path(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };
    if meta.is_dir() {
        fs::remove_dir_all(path).map_err(|e| format!("remove dir {}: {e}", path.display()))
    } else {
        fs::remove_file(path).map_err(|e| format!("remove file {}: {e}", path.display()))
    }
}

/// Inputs recorded when a case fails and its fixture is snapshotted.
pub struct FailureMeta<'a> {
    pub category: &'a str,
    pub scenario_id: &'a str,
    pub case_id: &'a str,
    pub error: &'a str,
    pub selection: &'a str,
    pub patch: &'a str,
}

fn workspace_root() -> PathBuf {
    if let Ok(root) = std::env::var("BOSK_WORKSPACE_ROOT") {
        return PathBuf::from(root);
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

fn failure_root() -> PathBuf {
    if let Ok(dir) = std::env::var("BOSK_GOLDEN_FAILURE_DIR") {
        return PathBuf::from(dir);
    }
    workspace_root()
        .join("target")
        .join("staging-golden-failures")
}

fn sanitize_case_id(case_id: &str) -> String {
    let mut out = String::new();
    for ch in case_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push_str("__");
        }
    }
    if out.is_empty() {
        out.push_str("case");
    }
    out
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create dump dir {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read dir entry {}: {e}", src.display()))?;
        let name = entry.file_name();
        if name == "bosk-oracle-index" || name == "bosk-oracle-index.lock" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if entry
            .file_type()
            .map_err(|e| format!("file type {}: {e}", src_path.display()))?
            .is_dir()
        {
            copy_dir_all(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "copy {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn copy_worktree_files(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create files dump {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read worktree {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("read worktree entry: {e}"))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry
            .file_type()
            .map_err(|e| format!("file type {}: {e}", src_path.display()))?
            .is_dir()
        {
            copy_worktree_files(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "copy worktree file {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Dump the failed case and the live repository snapshot under
/// `target/staging-golden-failures/<case-id>/`.
pub fn dump_fixture(repo: &Repo, meta: &FailureMeta<'_>) -> Result<PathBuf, String> {
    let root = failure_root();
    let dir = root.join(sanitize_case_id(meta.case_id));
    if dir.exists() {
        remove_path(&dir)?;
    }
    fs::create_dir_all(&dir).map_err(|e| format!("create failure dir {}: {e}", dir.display()))?;

    let json = format!(
        "{{\n  \"case_id\": \"{}\",\n  \"category\": \"{}\",\n  \"scenario_id\": \"{}\",\n  \"selection\": \"{}\",\n  \"error\": \"{}\"\n}}\n",
        json_escape(meta.case_id),
        json_escape(meta.category),
        json_escape(meta.scenario_id),
        json_escape(meta.selection),
        json_escape(meta.error)
    );
    fs::write(dir.join("case.json"), json).map_err(|e| format!("write case.json: {e}"))?;

    let ops = format!(
        "case_id: {}\ncategory: {}\nscenario_id: {}\nselection: {}\nerror:\n{}\n\n--- original patch ---\n{}\n",
        meta.case_id, meta.category, meta.scenario_id, meta.selection, meta.error, meta.patch
    );
    fs::write(dir.join("operations.txt"), ops).map_err(|e| format!("write operations.txt: {e}"))?;

    let replay = format!(
        "Replay from the workspace root:\n\n  cargo test -p diff-core --test staging_golden_500 -- --case \"{}\"\n\nOr with the environment variable (PowerShell):\n\n  $env:BOSK_STAGING_GOLDEN_CASE = \"{}\"\n  cargo test -p diff-core --test staging_golden_500\n",
        meta.case_id, meta.case_id
    );
    fs::write(dir.join("reproduce.txt"), replay).map_err(|e| format!("write reproduce.txt: {e}"))?;

    // Best-effort live state captures before copying the repository.
    if let Ok(text) = repo.git_str(&["ls-files", "-s"]) {
        let _ = fs::write(dir.join("ls-files.txt"), text);
    }
    if let Ok(text) = repo.cached_diff_str() {
        let _ = fs::write(dir.join("cached-diff.txt"), text);
    }
    if let Ok(text) = repo.unstaged_diff_str() {
        let _ = fs::write(dir.join("unstaged-diff.txt"), text);
    }
    if let Ok(text) = repo.git_str(&["status", "--short"]) {
        let _ = fs::write(dir.join("status.txt"), text);
    }

    copy_dir_all(repo.path(), &dir.join("repo"))?;
    copy_worktree_files(repo.path(), &dir.join("files"))?;
    Ok(dir)
}
