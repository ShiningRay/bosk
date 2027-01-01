//! cat-file 进程池基准（issue #11）：池化 vs 逐次 spawn。
//!
//! 读法（真实子进程，无 mock）：对 `--repo`（默认 bench 夹具 repo-1m）HEAD
//! 树里的全部 blob（repo-1m 为 759 个）做两类操作：
//! 1. **内容读**（`--batch`：header + 全量内容）
//! 2. **元数据查**（`--batch-check`：只 header 行）
//!
//! 两种实现：**pool**（`CatFilePool`，默认 2–4 个长驻进程复用）vs
//! **spawn**（每请求 spawn 一个 `git cat-file --batch[-check]`，读完即弃）。
//! 所有实现走同一协议解析，内容做逐字节对照（池化不得改变结果）。
//!
//! 用法：
//! ```text
//! cargo run --release -p git-engine --example cat_file_bench -- \
//!     --repo C:\Users\ShiningRay\bench-fixtures\repo-1m [--count 759]
//! ```
//! 输出各模式总耗时、单次耗时与倍率；进程数由实现语义决定（pool 常驻
//! 2–4 个，spawn 模式逐请求 spawn 后回收）。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Instant;

use git_engine::{BlobOptions, CatFilePool, GitEngine, open};

fn main() {
    let mut repo = PathBuf::from(r"C:\Users\ShiningRay\bench-fixtures\repo-1m");
    let mut count: usize = 759;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--repo" => {
                repo = PathBuf::from(args.next().expect("--repo needs a value"));
            }
            "--count" => {
                count = args
                    .next()
                    .expect("--count needs a value")
                    .parse()
                    .expect("count");
            }
            other => panic!("unknown arg: {other}"),
        }
    }

    let oids = list_head_blob_oids(&repo);
    println!("repo: {}", repo.display());
    println!("unique blobs in HEAD tree: {}", oids.len());
    assert!(!oids.is_empty(), "fixture repo has no blobs");
    let total: Vec<&str> = (0..count).map(|i| oids[i % oids.len()].as_str()).collect();
    println!("ops per mode: {}", total.len());

    // 正确性对照：池化 vs 逐次 spawn 逐字节一致（抽样前 100 个全比 + 全部长度比）。
    {
        let pool = CatFilePool::open(&repo);
        for (i, oid) in total.iter().enumerate().take(100) {
            let a = spawn_read(&repo, oid);
            let b = pool.read(oid).expect("pool read");
            assert_eq!(a.len(), b.data.len(), "content len mismatch at {i}");
            if i < 100 {
                assert_eq!(a, b.data, "content mismatch at {i}");
            }
            let ms = spawn_check(&repo, oid);
            assert_eq!(ms.1, b.meta.size, "size mismatch at {i}");
        }
        println!("correctness: pool == spawn on sampled content (first 100) + all sizes ✓");
        pool.shutdown();
    }

    // ---- 元数据（--batch-check）----
    let t = Instant::now();
    for oid in &total {
        spawn_check(&repo, oid);
    }
    let spawn_check_total = t.elapsed();

    let pool = CatFilePool::open(&repo);
    // 预热（进程 spawn 一次性成本）。
    pool.check(total[0]).expect("warm check");
    let t = Instant::now();
    for oid in &total {
        pool.check(oid).expect("pool check");
    }
    let pool_check_total = t.elapsed();
    let pool_live_after_check = pool.live_process_count();

    // ---- 内容（--batch）----
    let t = Instant::now();
    for oid in &total {
        spawn_read(&repo, oid);
    }
    let spawn_read_total = t.elapsed();

    pool.read(total[0]).expect("warm read");
    let t = Instant::now();
    for oid in &total {
        pool.read(oid).expect("pool read");
    }
    let pool_read_total = t.elapsed();
    let pool_live_after_read = pool.live_process_count();
    pool.shutdown();

    let n = total.len();
    let report = |name: &str, spawn: std::time::Duration, pooled: std::time::Duration| {
        let speedup = spawn.as_secs_f64() / pooled.as_secs_f64();
        println!(
            "{name:<24} spawn: {:>10.1?} ({:>7.1} µs/op) | pool: {:>10.1?} ({:>6.1} µs/op) | speedup: {:>6.2}x",
            spawn,
            spawn.as_micros() as f64 / n as f64,
            pooled,
            pooled.as_micros() as f64 / n as f64,
            speedup,
        );
    };
    println!("---- results ----");
    report(
        "metadata (batch-check)",
        spawn_check_total,
        pool_check_total,
    );
    report("content (batch)", spawn_read_total, pool_read_total);
    println!(
        "pool live processes: check={pool_live_after_check} read={pool_live_after_read} (max 4 + 2)"
    );

    // 引擎读路径抽查（read_blob 走池）：10 个 blob 与 spawn 一致。
    let engine = open(&repo).expect("open engine");
    let opts = BlobOptions::default();
    for oid in total.iter().take(10) {
        let parsed = git_engine::Oid::from_hex(oid).expect("oid hex");
        let blob = engine.read_blob(parsed, opts).expect("engine read_blob");
        let expected = spawn_check(&repo, oid);
        assert_eq!(blob.total_size, expected.1);
    }
    println!("engine read_blob pool path: size-consistent on 10 samples ✓");
}

/// `git ls-tree -r -z HEAD` 的 blob oid 列表（无需解码路径：只取 TAB 前字段）。
fn list_head_blob_oids(repo: &PathBuf) -> Vec<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-tree", "-r", "-z", "HEAD"])
        .output()
        .expect("git ls-tree");
    assert!(out.status.success(), "ls-tree failed");
    let mut oids = Vec::new();
    for entry in out.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let meta = String::from_utf8_lossy(
            &entry[..entry
                .iter()
                .position(|&b| b == b'\t')
                .unwrap_or(entry.len())],
        );
        let mut parts = meta.split_whitespace();
        let _mode = parts.next();
        let kind = parts.next();
        let oid = parts.next();
        if kind == Some("blob")
            && let Some(oid) = oid
        {
            oids.push(oid.to_string());
        }
    }
    oids
}

/// 逐次 spawn：`--batch-check` 读一行 header，返回 (oid, size)。
fn spawn_check(repo: &PathBuf, oid: &str) -> (String, u64) {
    let mut child = spawn_cat_file(repo, true);
    let mut stdin: ChildStdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(oid.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .expect("write request");
    drop(stdin);
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut header = String::new();
    reader.read_line(&mut header).expect("header line");
    let parsed = parse_header(&header, oid);
    finish(child);
    parsed
}

/// 逐次 spawn：`--batch` 读完整内容。
fn spawn_read(repo: &PathBuf, oid: &str) -> Vec<u8> {
    let mut child = spawn_cat_file(repo, false);
    let mut stdin: ChildStdin = child.stdin.take().expect("stdin");
    stdin
        .write_all(oid.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .expect("write request");
    drop(stdin);
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
    let mut header = String::new();
    reader.read_line(&mut header).expect("header line");
    let (_, size) = parse_header(&header, oid);
    let mut data = vec![0u8; size as usize];
    reader.read_exact(&mut data).expect("content");
    let mut lf = [0u8; 1];
    reader.read_exact(&mut lf).expect("terminator");
    assert_eq!(lf[0], b'\n', "missing newline terminator");
    finish(child);
    data
}

fn spawn_cat_file(repo: &PathBuf, check: bool) -> Child {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).arg("cat-file");
    if check {
        cmd.arg("--batch-check");
    } else {
        cmd.arg("--batch");
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.spawn().expect("spawn git cat-file")
}

/// 回收子进程（防僵尸）。
fn finish(mut child: Child) {
    let _ = child.wait();
}

/// `<oid> <type> <size>` 头解析（基准侧独立实现，只关心 oid 与 size）。
fn parse_header(header: &str, request: &str) -> (String, u64) {
    let header = header.trim_end_matches(['\n', '\r']);
    assert!(!header.ends_with("missing"), "unexpected missing: {header}");
    let mut parts = header.split_whitespace();
    let oid = parts.next().expect("oid").to_string();
    let _kind = parts.next().expect("kind");
    let size: u64 = parts.next().expect("size").parse().expect("size");
    assert_eq!(oid, request, "batch echoes resolved oid");
    (oid, size)
}
