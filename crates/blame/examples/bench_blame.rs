//! 可复现 blame 性能基准（真实 git 子进程 + 真实临时仓库，无 mock）。
//!
//! 默认构造 12,000 行文件与 4 次提交，分别测：
//! 1. `git blame --line-porcelain` 原始耗时（stdout 丢弃，不解析）；
//! 2. 同命令用 `output()` 捕获全部 stdout 的耗时与输出字节数；
//! 3. `blame::blame_file` 端到端耗时（spawn + 有界流式读取 + 解析 + 结果构建）。
//!
//! 用法：
//! ```text
//! cargo run --release -p blame --example bench_blame
//! cargo run --release -p blame --example bench_blame -- --repeat 20
//! cargo run --release -p blame --example bench_blame -- --repo path/to/repo --file src/lib.rs
//! cargo run --release -p blame --example bench_blame -- --repo path/to/repo --file a.txt --rev HEAD~1
//! ```

use std::fs;
use std::hint::black_box;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use blame::{BlameCommit, BlameLine, BlameOptions, BlameResult, blame_argv, blame_file};

fn main() {
    if let Err(err) = run() {
        eprintln!("bench_blame failed: {err}");
        std::process::exit(1);
    }
}

struct Args {
    repo: Option<PathBuf>,
    file: Option<String>,
    rev: Option<String>,
    repeat: usize,
    only_blame: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        repo: None,
        file: None,
        rev: None,
        repeat: 5,
        only_blame: false,
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--repo" => {
                args.repo = Some(PathBuf::from(iter.next().ok_or("--repo requires a value")?));
            }
            "--file" => {
                args.file = Some(iter.next().ok_or("--file requires a value")?);
            }
            "--rev" => {
                args.rev = Some(iter.next().ok_or("--rev requires a value")?);
            }
            "--repeat" => {
                let value = iter.next().ok_or("--repeat requires a value")?;
                args.repeat = value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --repeat value: {value}"))?;
                if args.repeat == 0 {
                    return Err("--repeat must be >= 1".to_owned());
                }
            }
            "--only-blame" => {
                args.only_blame = true;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if args.repo.is_some() != args.file.is_some() {
        return Err("--repo and --file must be provided together".to_owned());
    }
    Ok(args)
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let mut synthetic: Option<PathBuf> = None;
    let (repo, file, label) = match (args.repo, args.file) {
        (Some(repo), Some(file)) => {
            if !repo.is_dir() {
                return Err(format!("repo is not a directory: {}", repo.display()));
            }
            (repo, file, "existing repo".to_owned())
        }
        _ => {
            let repo = create_synthetic_repo()?;
            synthetic = Some(repo.clone());
            (
                repo,
                "src/big_12k.txt".to_owned(),
                "synthetic 12000-line file, 4 commits".to_owned(),
            )
        }
    };
    let mut options = BlameOptions::default();
    if let Some(rev) = args.rev {
        options = options.rev(rev);
    }
    let argv = blame_argv(&repo, &file, &options).map_err(|err| err.to_string())?;
    let argv_display = argv.join(" ");

    // 预热一次，避免首次 spawn/文件缓存影响。
    let warm = blame_file(&repo, &file, &options).map_err(|err| err.to_string())?;
    black_box(&warm);

    let mut raw_null = Vec::with_capacity(args.repeat);
    let mut raw_capture = Vec::with_capacity(args.repeat);
    let mut end_to_end = Vec::with_capacity(args.repeat);
    let mut captured_bytes = 0usize;
    let mut result: Option<BlameResult> = None;
    for _ in 0..args.repeat {
        if !args.only_blame {
            let started = Instant::now();
            let status = Command::new("git")
                .args(&argv)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|err| format!("spawn raw git null: {err}"))?;
            if !status.success() {
                return Err(format!("raw git null failed: {status}"));
            }
            raw_null.push(started.elapsed());

            let started = Instant::now();
            let output = Command::new("git")
                .args(&argv)
                .stdin(Stdio::null())
                .output()
                .map_err(|err| format!("spawn raw git capture: {err}"))?;
            if !output.status.success() {
                return Err(format!(
                    "raw git capture failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            captured_bytes = output.stdout.len();
            black_box(&output.stdout);
            raw_capture.push(started.elapsed());
        }

        let started = Instant::now();
        let blamed = blame_file(&repo, &file, &options).map_err(|err| err.to_string())?;
        end_to_end.push(started.elapsed());
        result = Some(blamed);
    }

    let result = result.expect("at least one repetition");
    let (content_bytes, heap_bytes) = result_memory(&result);
    println!("fixture: {label}");
    println!("argv: {argv_display}");
    println!("repeat: {}", args.repeat);
    if args.only_blame {
        println!("raw_git_null: skipped (--only-blame)");
        println!("raw_git_capture: skipped (--only-blame)");
    } else {
        println!("raw_git_null: {}", format_durations(&mut raw_null));
        println!(
            "raw_git_capture: {} stdout_bytes={captured_bytes}",
            format_durations(&mut raw_capture)
        );
    }
    println!(
        "blame_file: {} lines={} commits={}",
        format_durations(&mut end_to_end),
        result.len(),
        result.commits.len()
    );
    println!("result_memory: content_bytes={content_bytes} estimated_heap_bytes={heap_bytes}");
    if let Some(repo) = synthetic {
        let _ = fs::remove_dir_all(repo);
    }
    Ok(())
}

fn format_durations(samples: &mut [Duration]) -> String {
    samples.sort_unstable();
    let min = samples[0];
    let max = samples[samples.len() - 1];
    let median = if samples.len() % 2 == 1 {
        samples[samples.len() / 2]
    } else {
        let high = samples[samples.len() / 2];
        let low = samples[samples.len() / 2 - 1];
        (low + high) / 2
    };
    let mean_nanos =
        samples.iter().map(|sample| sample.as_nanos()).sum::<u128>() / samples.len() as u128;
    format!(
        "median={:.3} ms mean={:.3} ms min={:.3} ms max={:.3} ms",
        median.as_secs_f64() * 1000.0,
        mean_nanos as f64 / 1_000_000.0,
        min.as_secs_f64() * 1000.0,
        max.as_secs_f64() * 1000.0
    )
}

fn result_memory(result: &BlameResult) -> (usize, usize) {
    let mut content_bytes = 0usize;
    let mut heap_bytes = result.lines.capacity() * std::mem::size_of::<BlameLine>()
        + result.commits.capacity()
            * (std::mem::size_of::<String>() + std::mem::size_of::<BlameCommit>());
    for line in &result.lines {
        content_bytes += line.content.len();
        heap_bytes += line.oid.capacity()
            + line.author.capacity()
            + line.author_mail.as_ref().map_or(0, String::capacity)
            + line.summary.capacity()
            + line.content.capacity();
    }
    for (key, commit) in &result.commits {
        heap_bytes += key.capacity()
            + commit.oid.capacity()
            + commit.author.capacity()
            + commit.author_mail.as_ref().map_or(0, String::capacity)
            + commit.author_tz.as_ref().map_or(0, String::capacity)
            + commit.committer.as_ref().map_or(0, String::capacity)
            + commit.committer_mail.as_ref().map_or(0, String::capacity)
            + commit.committer_tz.as_ref().map_or(0, String::capacity)
            + commit.summary.capacity()
            + commit.filename.as_ref().map_or(0, String::capacity)
            + commit.previous.as_ref().map_or(0, |prev| {
                prev.oid.capacity() + prev.filename.as_ref().map_or(0, String::capacity)
            });
    }
    (content_bytes, heap_bytes)
}

fn create_synthetic_repo() -> Result<PathBuf, String> {
    let root = std::env::temp_dir().join(format!(
        "bosk-blame-bench-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&root).map_err(|err| format!("create bench dir: {err}"))?;
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("src")).map_err(|err| format!("create repo: {err}"))?;
    run_git(&repo, &["init", "-q"])?;
    run_git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    run_git(&repo, &["config", "user.name", "Bosk Bench"])?;
    run_git(&repo, &["config", "user.email", "bench@bosk.local"])?;
    run_git(&repo, &["config", "core.autocrlf", "false"])?;
    run_git(&repo, &["config", "commit.gpgsign", "false"])?;
    run_git(&repo, &["config", "core.hooksPath", ".git/hooks"])?;

    let mut lines: Vec<String> = (1..=12_000)
        .map(|index| format!("line {index:05} {}", "x".repeat(30)))
        .collect();
    commit_file(
        &repo,
        "src/big_12k.txt",
        &lines,
        ("Alice Zhang", "alice@example.com"),
        1_700_000_000,
        "feat: add 12k line file",
    )?;
    for index in [99usize, 2499, 11_999] {
        lines[index] = format!("bob line {:05}", index + 1);
    }
    commit_file(
        &repo,
        "src/big_12k.txt",
        &lines,
        ("Bob Stone", "bob@example.com"),
        1_700_000_060,
        "fix: touch three lines",
    )?;
    lines[5999] = "carol line 06000".to_owned();
    commit_file(
        &repo,
        "src/big_12k.txt",
        &lines,
        ("Carol Diaz", "carol@example.com"),
        1_700_000_120,
        "feat: touch line 6000",
    )?;
    lines[0] = "alice line 00001".to_owned();
    commit_file(
        &repo,
        "src/big_12k.txt",
        &lines,
        ("Alice Zhang", "alice@example.com"),
        1_700_000_180,
        "docs: touch first line",
    )?;
    Ok(repo)
}

fn commit_file(
    repo: &Path,
    relative: &str,
    lines: &[String],
    author: (&str, &str),
    timestamp: i64,
    message: &str,
) -> Result<(), String> {
    let mut content = lines.join("\n");
    content.push('\n');
    let path = repo.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("create parent: {err}"))?;
    }
    let mut file = fs::File::create(&path).map_err(|err| format!("create file: {err}"))?;
    file.write_all(content.as_bytes())
        .map_err(|err| format!("write file: {err}"))?;
    drop(file);
    run_git(repo, &["add", "-A"])?;
    let date = format!("{timestamp} +0000");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["commit", "-q", "-m", message])
        .env("GIT_AUTHOR_NAME", author.0)
        .env("GIT_AUTHOR_EMAIL", author.1)
        .env("GIT_COMMITTER_NAME", author.0)
        .env("GIT_COMMITTER_EMAIL", author.1)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .map_err(|err| format!("spawn git commit: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

fn run_git(repo: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|err| format!("spawn git {args:?}: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}
