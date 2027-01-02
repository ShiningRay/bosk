//! 基准夹具定位、缺失提示与 `--generate-small` 小型合成夹具生成。

use std::fs;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// 默认夹具根目录：环境变量 > Windows 开发机约定路径 > `$HOME/bench-fixtures`。
pub fn default_fixtures_dir() -> PathBuf {
    for key in ["BOSK_PERF_FIXTURES", "BOSK_BENCH_FIXTURES"] {
        if let Some(v) = std::env::var_os(key)
            && !v.is_empty()
        {
            return PathBuf::from(v);
        }
    }
    if cfg!(target_os = "windows") {
        PathBuf::from(r"C:\Users\ShiningRay\bench-fixtures")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join("bench-fixtures")
    } else {
        PathBuf::from("bench-fixtures")
    }
}

pub fn looks_like_git_repo(path: &Path) -> bool {
    path.is_dir() && path.join(".git").exists()
}

/// 缺失夹具时的可复制命令提示（不会自动执行长时间生成）。
pub fn fixture_generation_hint(fixtures_dir: &Path) -> String {
    let repo = fixtures_dir.join("repo-1m");
    let dirty = fixtures_dir.join("dirty-50k");
    let bench_gen = if cfg!(target_os = "windows") {
        r"tools\bench-gen\target\release\bench-gen.exe"
    } else {
        "tools/bench-gen/target/release/bench-gen"
    };
    format!(
        "缺少基准夹具（不会自动长时间生成）。生成方式：\n  \
         a) 完整 §6.4 夹具（repo-1m 约 10–15 分钟；dirty-50k 约 2–5 分钟）：\n    \
            cargo build --release --manifest-path tools/bench-gen/Cargo.toml\n    \
            {bench_gen} gen-repo --commits 1000000 --out \"{}\" --branches 8 --checkpoint-every 50000\n    \
            {bench_gen} gen-dirty --files 50000 --out \"{}\"\n  \
         b) CI/快速冒烟（小型合成夹具 repo-small / dirty-small）：\n    \
            perf-gate --fixtures \"{}\" --generate-small",
        repo.display(),
        dirty.display(),
        fixtures_dir.display()
    )
}

/// 小型合成夹具生成结果的元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmallFixtureInfo {
    pub repo_path: PathBuf,
    pub repo_commits: usize,
    pub dirty_path: PathBuf,
    pub dirty_files: usize,
    pub dirty_tracked: usize,
    pub dirty_modified: usize,
    pub dirty_untracked: usize,
}

/// 确保 `--generate-small` 夹具存在（已存在且为 git 仓则复用；`regenerate` 时重建）。
pub fn ensure_small_fixtures(
    fixtures_dir: &Path,
    commits: usize,
    files: usize,
    regenerate: bool,
) -> Result<SmallFixtureInfo, String> {
    let repo_path = fixtures_dir.join("repo-small");
    let dirty_path = fixtures_dir.join("dirty-small");
    fs::create_dir_all(fixtures_dir)
        .map_err(|e| format!("创建夹具目录 {} 失败: {e}", fixtures_dir.display()))?;

    if regenerate {
        for path in [&repo_path, &dirty_path] {
            if path.exists() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("清理小型夹具 {} 失败: {e}", path.display()))?;
            }
        }
    }

    if looks_like_git_repo(&repo_path) {
        // 复用时确认 commit 数符合预期；不符则重建（例如配置调大了 small_commits）。
        if git_rev_count(&repo_path).ok() != Some(commits) {
            fs::remove_dir_all(&repo_path).map_err(|e| format!("重建 repo-small 失败: {e}"))?;
        }
    }
    if !looks_like_git_repo(&repo_path) {
        generate_small_repo(&repo_path, commits)?;
    }

    if looks_like_git_repo(&dirty_path) {
        // 复用时只检查工作区是否有脏文件；规模变化则由调用方 --regenerate-small 控制。
        if !repo_has_dirty_entries(&dirty_path) {
            fs::remove_dir_all(&dirty_path).map_err(|e| format!("重建 dirty-small 失败: {e}"))?;
        }
    }
    let dirty_stats = if !looks_like_git_repo(&dirty_path) {
        generate_small_dirty(&dirty_path, files)?
    } else {
        // 复用已有夹具：只统计当前状态（tracked/modified/untracked 由 git status 得出）。
        reused_dirty_stats(&dirty_path, files)?
    };

    Ok(SmallFixtureInfo {
        repo_path,
        repo_commits: commits,
        dirty_path,
        dirty_files: dirty_stats.total_files,
        dirty_tracked: dirty_stats.tracked_files,
        dirty_modified: dirty_stats.modified_files,
        dirty_untracked: dirty_stats.untracked_files,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmallDirtyStats {
    pub total_files: usize,
    pub tracked_files: usize,
    pub modified_files: usize,
    pub untracked_files: usize,
}

/// 用 `git fast-import` 生成线性 `commits` 提交的小型仓库（真实 git 仓库，非 mock）。
pub fn generate_small_repo(out: &Path, commits: usize) -> Result<(), String> {
    if commits == 0 {
        return Err("small_commits 必须 >= 1".to_string());
    }
    fs::create_dir_all(out).map_err(|e| format!("创建 {} 失败: {e}", out.display()))?;
    if out.join(".git").exists() {
        fs::remove_dir_all(out.join(".git"))
            .map_err(|e| format!("清理 {} 旧 .git 失败: {e}", out.display()))?;
    }
    git_ok(out, &["init", "-q"], "git init")?;
    git_ok(
        out,
        &["config", "user.name", "Bosk Perf Gate"],
        "git config name",
    )?;
    git_ok(
        out,
        &["config", "user.email", "perf-gate@bosk.local"],
        "git config email",
    )?;
    git_ok(
        out,
        &["config", "core.autocrlf", "false"],
        "git config autocrlf",
    )?;
    git_ok(
        out,
        &["config", "commit.gpgsign", "false"],
        "git config gpgsign",
    )?;

    let mut child = git_command(out, &["fast-import", "--quiet", "--done", "--force"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 git fast-import 失败: {e}"))?;
    {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法获取 git fast-import stdin".to_string())?;
        let mut w = BufWriter::new(stdin);
        let write_result = (|| -> Result<(), String> {
            for i in 0..commits {
                let blob_mark = i + 1;
                let commit_mark = commits + i + 1;
                let content = format!("// small fixture commit {i}\n");
                writeln!(w, "blob").map_err(io_err)?;
                writeln!(w, "mark :{blob_mark}").map_err(io_err)?;
                writeln!(w, "data {}", content.len()).map_err(io_err)?;
                w.write_all(content.as_bytes()).map_err(io_err)?;

                let message = format!("small fixture commit {i}\n");
                let timestamp = 1_700_000_000u64 + i as u64 * 60;
                writeln!(w, "commit refs/heads/main").map_err(io_err)?;
                writeln!(w, "mark :{commit_mark}").map_err(io_err)?;
                writeln!(
                    w,
                    "committer Bosk Perf Gate <perf-gate@bosk.local> {timestamp} +0000"
                )
                .map_err(io_err)?;
                writeln!(w, "data {}", message.len()).map_err(io_err)?;
                w.write_all(message.as_bytes()).map_err(io_err)?;
                writeln!(w, "M 100644 :{blob_mark} src/file_{:02}.txt", i % 32).map_err(io_err)?;
            }
            writeln!(w, "done").map_err(io_err)?;
            w.flush().map_err(io_err)?;
            Ok(())
        })();
        drop(w);
        if let Err(err) = write_result {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("等待 git fast-import 失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git fast-import 失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    git_ok(
        out,
        &["symbolic-ref", "HEAD", "refs/heads/main"],
        "git symbolic-ref HEAD",
    )?;
    git_ok(out, &["reset", "-q", "--hard"], "git reset --hard")?;
    let count = git_rev_count(out)?;
    if count != commits {
        return Err(format!(
            "小型仓库生成校验失败：rev-list --count HEAD = {count}，期望 {commits}"
        ));
    }
    Ok(())
}

/// 生成 95% 跟踪 / 10% 已修改 / 5% 未跟踪的小型脏工作区（与 tools/bench-gen gen-dirty 同规则）。
pub fn generate_small_dirty(out: &Path, total_files: usize) -> Result<SmallDirtyStats, String> {
    if total_files == 0 {
        return Err("small_files 必须 >= 1".to_string());
    }
    fs::create_dir_all(out).map_err(|e| format!("创建 {} 失败: {e}", out.display()))?;
    if out.join(".git").exists() {
        for entry in fs::read_dir(out).map_err(|e| format!("读取 {} 失败: {e}", out.display()))?
        {
            let entry = entry.map_err(|e| format!("遍历 {} 失败: {e}", out.display()))?;
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path).map_err(|e| format!("清理旧夹具失败: {e}"))?;
            } else {
                fs::remove_file(&path).map_err(|e| format!("清理旧夹具失败: {e}"))?;
            }
        }
    }
    git_ok(out, &["init", "-q"], "git init")?;
    git_ok(
        out,
        &["config", "user.name", "Bosk Perf Gate"],
        "git config name",
    )?;
    git_ok(
        out,
        &["config", "user.email", "perf-gate@bosk.local"],
        "git config email",
    )?;
    git_ok(
        out,
        &["config", "core.autocrlf", "false"],
        "git config autocrlf",
    )?;
    git_ok(
        out,
        &["config", "commit.gpgsign", "false"],
        "git config gpgsign",
    )?;

    let mut tracked = 0usize;
    let mut modified = 0usize;
    let mut untracked = 0usize;
    let mut created_dirs = std::collections::BTreeSet::new();
    for idx in 0..total_files {
        let bucket = idx % 20;
        let rel = dirty_rel_path(idx);
        if let Some(parent) = rel.parent()
            && created_dirs.insert(parent.to_path_buf())
        {
            fs::create_dir_all(out.join(parent))
                .map_err(|e| format!("创建目录 {parent:?} 失败: {e}"))?;
        }
        let full = out.join(&rel);
        if bucket == 2 {
            untracked += 1;
            // 未跟踪文件在基线提交之后才写入（见下）。
        } else {
            tracked += 1;
            fs::write(&full, format!("seed {idx}\n")).map_err(io_err)?;
            if bucket == 0 || bucket == 1 {
                modified += 1;
            }
        }
    }
    git_ok(out, &["add", "-A"], "git add -A")?;
    git_ok(
        out,
        &["commit", "-q", "-m", "small dirty fixture baseline"],
        "git commit baseline",
    )?;
    for idx in 0..total_files {
        let bucket = idx % 20;
        let full = out.join(dirty_rel_path(idx));
        if bucket == 2 {
            fs::write(&full, format!("untracked {idx}\n")).map_err(io_err)?;
        } else if bucket == 0 || bucket == 1 {
            fs::write(&full, format!("dirty {idx}\n")).map_err(io_err)?;
        }
    }
    Ok(SmallDirtyStats {
        total_files,
        tracked_files: tracked,
        modified_files: modified,
        untracked_files: untracked,
    })
}

fn reused_dirty_stats(out: &Path, fallback_total: usize) -> Result<SmallDirtyStats, String> {
    let text = git_ok(out, &["status", "--porcelain"], "git status --porcelain")?;
    let mut modified = 0usize;
    let mut untracked = 0usize;
    for line in text.lines() {
        if line.starts_with("??") {
            untracked += 1;
        } else if !line.trim().is_empty() {
            modified += 1;
        }
    }
    let listed = git_ok(out, &["ls-files"], "git ls-files")?;
    let tracked = listed.lines().filter(|l| !l.is_empty()).count();
    let total = tracked + untracked;
    let total = if total == 0 { fallback_total } else { total };
    Ok(SmallDirtyStats {
        total_files: total,
        tracked_files: tracked,
        modified_files: modified,
        untracked_files: untracked,
    })
}

fn dirty_rel_path(idx: usize) -> PathBuf {
    PathBuf::from(format!("d{:04}", idx / 250)).join(format!("file_{idx:05}.txt"))
}

fn repo_has_dirty_entries(out: &Path) -> bool {
    git_ok(out, &["status", "--porcelain"], "git status")
        .map(|text| text.lines().any(|l| !l.trim().is_empty()))
        .unwrap_or(false)
}

fn git_rev_count(out: &Path) -> Result<usize, String> {
    let text = git_ok(
        out,
        &["rev-list", "--count", "HEAD"],
        "git rev-list --count HEAD",
    )?;
    text.trim()
        .parse::<usize>()
        .map_err(|_| format!("无法解析 rev-list --count 输出: {text:?}"))
}

fn empty_gitconfig() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::temp_dir().join(format!(
            "bosk-perf-gate-empty-gitconfig-{}",
            std::process::id()
        ));
        let _ = fs::write(&path, "");
        path
    })
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig());
    cmd
}

fn git_ok(dir: &Path, args: &[&str], label: &str) -> Result<String, String> {
    let output = git_command(dir, args)
        .output()
        .map_err(|e| format!("执行 {label} 失败: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{label} 失败（exit={:?}）：{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn io_err(err: std::io::Error) -> String {
    format!("写入小型夹具数据失败: {err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "bosk-perf-gate-test-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn hint_names_bench_gen_commands_and_paths() {
        let dir = PathBuf::from(r"C:\bench-fixtures");
        let hint = fixture_generation_hint(&dir);
        assert!(hint.contains("gen-repo --commits 1000000"));
        assert!(hint.contains("gen-dirty --files 50000"));
        assert!(hint.contains("--generate-small"));
        assert!(hint.contains("repo-1m"));
        assert!(hint.contains("dirty-50k"));
        assert!(hint.contains("不会自动长时间生成"));
    }

    #[test]
    fn generates_small_repo_with_real_git() {
        let dir = unique_temp_dir("repo");
        generate_small_repo(&dir, 25).expect("generate small repo");
        assert!(looks_like_git_repo(&dir));
        assert_eq!(git_rev_count(&dir).unwrap(), 25);
        let head = git_ok(&dir, &["rev-parse", "--verify", "HEAD"], "rev-parse HEAD").unwrap();
        assert_eq!(head.trim().len(), 40);
        // 工作区干净（reset --hard 后）。
        let status = git_ok(&dir, &["status", "--porcelain"], "status").unwrap();
        assert!(
            status.trim().is_empty(),
            "status should be clean: {status:?}"
        );
        // 文件真实存在（32 个轮转槽位，25 次提交覆盖 25 个）。
        let files = fs::read_dir(dir.join("src")).unwrap().count();
        assert_eq!(files, 25);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generates_small_dirty_with_expected_dirty_split() {
        let dir = unique_temp_dir("dirty");
        let stats = generate_small_dirty(&dir, 200).expect("generate small dirty");
        assert_eq!(stats.total_files, 200);
        // 2/20 = 10% modified，1/20 = 5% untracked，其余 85% 干净 + 修改文件仍是 tracked。
        assert_eq!(stats.untracked_files, 10);
        assert_eq!(stats.modified_files, 20);
        assert_eq!(stats.tracked_files, 190);
        let status = git_ok(&dir, &["status", "--porcelain"], "status").unwrap();
        let lines: Vec<&str> = status.lines().filter(|l| !l.trim().is_empty()).collect();
        // 20 个 modified + 10 个 untracked = 30（git status 默认折叠目录，所以按行数可能更少；
        // 这里用 -uall 精确计数）。
        let status_all = git_ok(&dir, &["status", "--porcelain", "-uall"], "status -uall").unwrap();
        let all_lines: Vec<&str> = status_all
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        assert_eq!(all_lines.len(), 30, "status lines: {lines:?}");
        assert_eq!(all_lines.iter().filter(|l| l.starts_with("??")).count(), 10);
        let _ = fs::remove_dir_all(&dir);
    }
}
