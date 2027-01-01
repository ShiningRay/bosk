//! CatFilePool 集成测试（issue #11）：真实 git 临时仓库，不 mock。
//! 覆盖：内容/元数据读取、rev 语法（`<oid>:<path>`、`<oid>^{tree}`）、
//! 坏 rev 后管道同步、并发读、子进程崩溃重启、超时关闭回收、
//! drop 无泄漏（pid 全部消失）、空闲回收、GixEngine 读路径对接。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use git_engine::{
    BlobOptions, CatFileConfig, CatFilePool, CatFileType, EngineErrorKind, GitEngine, GixEngine,
    Oid, open,
};

/// 夹具：临时 git 仓库（与 engine_api.rs 同款模式）。
struct Fixture {
    path: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-cat-file-pool-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture dir");
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.email", "test@bosk.local"]);
        git(&path, &["config", "user.name", "Bosk Test"]);
        Fixture { path }
    }

    fn write_file(&self, rel: &str, content: &[u8]) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(full, content).expect("write file");
    }

    fn commit_all(&self, message: &str) {
        git(&self.path, &["add", "-A"]);
        git(&self.path, &["commit", "-m", message]);
    }

    /// `git rev-parse <expr>` → Oid。
    fn rev_parse(&self, expr: &str) -> Oid {
        let out = Command::new("git")
            .args(["rev-parse", expr])
            .current_dir(&self.path)
            .output()
            .expect("spawn git rev-parse");
        assert!(out.status.success(), "rev-parse {expr} failed");
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Oid::from_hex(&hex).expect("rev-parse output is 40-hex")
    }

    fn engine(&self) -> GixEngine {
        open(&self.path).expect("open fixture repo")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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

/// pid 是否仍存活（Windows: tasklist；Unix: kill -0）。
fn pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("spawn tasklist");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|token| token == pid.to_string())
    }
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .output()
            .is_ok_and(|out| out.status.success())
    }
}

/// 轮询等待 pid 消失（进程终止在 OS 层完全落地）。
fn wait_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !pid_alive(pid)
}

/// 外部强制终止进程树（Windows 上 `git` 可能是派生真 git 的包装进程，
/// 必须带 /T 才能连同真 git 一起击杀）。
fn kill_pid(pid: u32) {
    #[cfg(windows)]
    let success = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .output()
        .expect("spawn taskkill")
        .status
        .success();
    #[cfg(not(windows))]
    let success = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output()
        .expect("spawn kill")
        .status
        .success();
    assert!(success, "failed to kill pid {pid}");
}

/// 标准夹具仓库：根目录 a.txt、b.bin（含 NUL）、sub/nested.txt、empty.txt，
/// 加一个 1 MiB 的 big.bin（单独提交，方便取 oid）。
fn fixture_with_files(name: &str) -> (Fixture, Vec<(String, Vec<u8>)>) {
    let f = Fixture::new(name);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..20 {
        files.push((
            format!("file-{i:02}.txt"),
            format!("content of file {i}\npayload line two\n").into_bytes(),
        ));
    }
    files.push(("a.txt".into(), b"alpha content\n".to_vec()));
    files.push(("b.bin".into(), b"bin\0ary\0content".to_vec()));
    files.push(("sub/nested.txt".into(), b"nested file\n".to_vec()));
    files.push(("empty.txt".into(), Vec::new()));
    for (name, content) in &files {
        f.write_file(name, content);
    }
    f.commit_all("fixture files");
    f.write_file("big.bin", vec![b'x'; 1024 * 1024].as_slice());
    f.commit_all("big file");
    (f, files)
}

const BIG_SIZE: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// 基本读路径
// ---------------------------------------------------------------------------

#[test]
fn read_content_and_metadata() {
    let (f, files) = fixture_with_files("basic");
    let pool = CatFilePool::open(&f.path);

    for (name, content) in &files {
        let oid = f.rev_parse(&format!("HEAD:{name}"));
        // `--batch`：内容。
        let obj = pool.read(&oid.to_string()).expect("pool read");
        assert_eq!(obj.meta.oid, oid, "回带 oid");
        assert_eq!(obj.meta.kind, CatFileType::Blob);
        assert_eq!(
            obj.data.as_slice(),
            content.as_slice(),
            "内容应精确一致 ({name})"
        );
        assert_eq!(obj.data.len() as u64, obj.meta.size);
        // `--batch-check`：只元数据。
        let meta = pool.check(&oid.to_string()).expect("pool check");
        assert_eq!(meta, obj.meta, "check 与 read 的元数据一致 ({name})");
    }

    // tree / `^{tree}` 剥离。
    let head = f.rev_parse("HEAD");
    let tree = f.rev_parse("HEAD^{tree}");
    let meta_tree = pool.check(&tree.to_string()).expect("check tree");
    assert_eq!(meta_tree.kind, CatFileType::Tree);
    let peeled = pool
        .read(&format!("{head}^{{tree}}"))
        .expect("read ^{tree}");
    assert_eq!(peeled.meta.oid, tree, "^{tree} 应剥到同一棵树");
    assert_eq!(peeled.meta.kind, CatFileType::Tree);
    // 大小与 `git cat-file -s` 对照。
    let out = Command::new("git")
        .args(["cat-file", "-s", &tree.to_string()])
        .current_dir(&f.path)
        .output()
        .expect("git cat-file -s");
    let git_size: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("size");
    assert_eq!(peeled.meta.size, git_size, "tree 大小与 git 对照");
}

#[test]
fn rev_path_requests() {
    let (f, files) = fixture_with_files("revpath");
    let pool = CatFilePool::open(&f.path);
    let head = f.rev_parse("HEAD");

    // `<oid>:<path>` 命中 blob。
    let obj = pool.read(&format!("{head}:a.txt")).expect("read rev:path");
    assert_eq!(obj.data, b"alpha content\n");
    assert_eq!(obj.meta.kind, CatFileType::Blob);
    // 子目录文件。
    let obj = pool
        .read(&format!("{head}:sub/nested.txt"))
        .expect("read nested");
    assert_eq!(obj.data, b"nested file\n");
    // 目录 → tree 类型（调用方据此判「该路径无 blob」）。
    let meta = pool.check(&format!("{head}:sub")).expect("check dir");
    assert_eq!(meta.kind, CatFileType::Tree);
    // 缺失路径 → missing。
    let err = pool.check(&format!("{head}:no/such/file.txt")).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    let err = pool.read(&format!("{head}:no/such/file.txt")).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    // 空文件：size 0、内容空、仍成功。
    let obj = pool
        .read(&format!("{head}:empty.txt"))
        .expect("read empty file");
    assert_eq!(obj.meta.size, 0);
    assert!(obj.data.is_empty());
    // 二进制文件原样透传。
    let bin = files.iter().find(|(n, _)| n == "b.bin").expect("b.bin");
    let obj = pool.read(&format!("{head}:b.bin")).expect("read bin");
    assert_eq!(obj.data, bin.1);
}

// ---------------------------------------------------------------------------
// 坏 rev 不污染管道
// ---------------------------------------------------------------------------

#[test]
fn missing_rev_keeps_pipe_in_sync() {
    let (f, files) = fixture_with_files("badrev");
    let pool = CatFilePool::open(&f.path);
    let good = f.rev_parse(&format!("HEAD:{}", files[0].0));
    let missing = Oid::from_hex(&"a".repeat(40)).expect("40 hex");
    // 先用好请求预热（进程按需 spawn），再采「坏请求前」的 pid 集。
    pool.read(&good.to_string()).expect("warm read");
    pool.check(&good.to_string()).expect("warm check");
    let before = pool.process_ids();
    assert_eq!(before.len(), 3, "内容池 2 + 元数据池 1（预热后）");

    // 坏 oid → missing；随后紧接好请求必须成功（同一批进程，管道同步）。
    let err = pool.read(&missing.to_string()).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    let err = pool.check(&missing.to_string()).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    let err = pool.read(&format!("{missing}:whatever.txt")).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    let err = pool.check("not-an-object-spec").unwrap_err();
    assert_eq!(
        err.kind,
        EngineErrorKind::ObjectMissing,
        "git 对无法解析的请求回 missing"
    );

    let obj = pool.read(&good.to_string()).expect("read after missing");
    assert_eq!(obj.data, files[0].1);
    let meta = pool.check(&good.to_string()).expect("check after missing");
    assert_eq!(meta.kind, CatFileType::Blob);
    // 同一批进程在坏请求前后保持存活（没有因坏 rev 被回收重建）。
    let after = pool.process_ids();
    assert_eq!(before.len(), after.len(), "坏 rev 不应改变进程数");
    for pid in &before {
        assert!(
            after.contains(pid),
            "进程 {pid} 应仍在池中（未被坏请求污染）"
        );
    }
}

// ---------------------------------------------------------------------------
// 并发
// ---------------------------------------------------------------------------

#[test]
fn concurrent_reads_across_threads() {
    let (f, files) = fixture_with_files("concurrent");
    let cfg = CatFileConfig {
        min_processes: 2,
        max_processes: 4,
        ..CatFileConfig::default()
    };
    let pool = Arc::new(CatFilePool::open_with_config(&f.path, cfg).expect("config valid"));
    let oids: Vec<Oid> = files
        .iter()
        .map(|(name, _)| f.rev_parse(&format!("HEAD:{name}")))
        .collect();

    // 预热（补齐保活进程）后再并发。
    pool.read(&oids[0].to_string()).expect("warm up");
    let mut handles = Vec::new();
    for t in 0..8 {
        let pool = Arc::clone(&pool);
        let oids = oids.clone();
        let files = files.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..25 {
                let idx = (t * 7 + i) % oids.len();
                let obj = pool
                    .read(&oids[idx].to_string())
                    .unwrap_or_else(|err| panic!("thread {t} read {idx}: {err}"));
                assert_eq!(obj.data, files[idx].1, "thread {t} 内容错位 idx={idx}");
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread");
    }
    assert!(
        pool.live_process_count() <= 4 + 2,
        "并发下进程数应受 max 约束（check 池另计）"
    );
    pool.shutdown();
}

// ---------------------------------------------------------------------------
// 崩溃重启
// ---------------------------------------------------------------------------

#[test]
fn crash_restart_recovers_pool() {
    let (f, files) = fixture_with_files("crash");
    let pool = CatFilePool::open(&f.path);
    let good = f.rev_parse(&format!("HEAD:{}", files[0].0));

    pool.read(&good.to_string()).expect("warm up");
    let pids = pool.process_ids();
    assert_eq!(pids.len(), 2, "保活下限应补齐 2 个 --batch 进程");
    // 外部击杀全部子进程（模拟 git 崩溃）。
    for pid in &pids {
        kill_pid(*pid);
    }
    // 下一次调用自动重启并成功。
    let obj = pool
        .read(&good.to_string())
        .expect("read after crash restart");
    assert_eq!(obj.data, files[0].1);
    let new_pids = pool.process_ids();
    assert_eq!(new_pids.len(), 2, "重启后仍应保活 2 个");
    for old in &pids {
        assert!(!new_pids.contains(old), "旧进程 {old} 不应再出现在池中");
        assert!(
            wait_pid_gone(*old, Duration::from_secs(5)),
            "旧进程 {old} 应已被回收"
        );
    }
    // 新进程继续服务。
    let obj = pool
        .read(&good.to_string())
        .expect("read on restarted pool");
    assert_eq!(obj.data, files[0].1);
    pool.shutdown();
}

// ---------------------------------------------------------------------------
// 超时 / 关闭 / 取消
// ---------------------------------------------------------------------------

#[test]
fn shutdown_kills_children_and_cancels_requests() {
    let (f, files) = fixture_with_files("shutdown");
    let pool = Arc::new(CatFilePool::open(&f.path));
    let oids: Vec<Oid> = files
        .iter()
        .map(|(name, _)| f.rev_parse(&format!("HEAD:{name}")))
        .collect();
    pool.read(&oids[0].to_string()).expect("warm up");
    let pids = pool.process_ids();
    assert!(!pids.is_empty());

    // 后台线程持续读；shutdown 后其请求必须立刻收尾（Cancelled）。
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let pool = Arc::clone(&pool);
        let oids = oids.clone();
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut i = 0usize;
            while !stop.load(Ordering::Relaxed) {
                match pool.read(&oids[i % oids.len()].to_string()) {
                    Ok(_) => {}
                    Err(err) => {
                        assert!(
                            err.kind == EngineErrorKind::Cancelled,
                            "shutdown 后的失败应报 Cancelled，得到 {err:?}"
                        );
                        break;
                    }
                }
                i += 1;
            }
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    pool.shutdown();
    stop.store(true, Ordering::Relaxed);
    worker.join().expect("worker thread joins after shutdown");

    for pid in &pids {
        assert!(
            wait_pid_gone(*pid, Duration::from_secs(5)),
            "pid {pid} 应已死亡"
        );
    }
    assert_eq!(pool.live_process_count(), 0, "shutdown 后无存活子进程");
    // 幂等 + 关闭后所有请求报 Cancelled。
    pool.shutdown();
    let err = pool.read(&oids[0].to_string()).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::Cancelled);
    let err = pool.check(&oids[0].to_string()).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::Cancelled);
}

#[test]
fn pool_drop_reaps_all_children_no_zombies() {
    let (f, files) = fixture_with_files("leak");
    let good = f.rev_parse(&format!("HEAD:{}", files[0].0));
    for cycle in 0..5 {
        let pool = CatFilePool::open(&f.path);
        pool.read(&good.to_string()).expect("warm up");
        pool.check(&good.to_string()).expect("warm check");
        let pids = pool.process_ids();
        assert!(
            pids.len() >= 3,
            "cycle {cycle}: 内容池 + 元数据池都应有进程"
        );
        drop(pool);
        for pid in pids {
            assert!(
                wait_pid_gone(pid, Duration::from_secs(5)),
                "cycle {cycle}: pid {pid} 在池 drop 后仍存活（泄漏/僵尸）"
            );
        }
    }
}

#[test]
fn idle_reap_recycles_above_min() {
    let (f, files) = fixture_with_files("idle");
    let good = f.rev_parse(&format!("HEAD:{}", files[0].0));
    let cfg = CatFileConfig {
        min_processes: 0,
        max_processes: 2,
        idle_timeout: Some(Duration::from_millis(120)),
        ..CatFileConfig::default()
    };
    let pool = CatFilePool::open_with_config(&f.path, cfg).expect("config valid");
    pool.read(&good.to_string()).expect("first read");
    let first = pool.process_ids();
    assert_eq!(first.len(), 1);
    // 闲置超过 idle_timeout：下次检出回收旧进程、起新进程。
    std::thread::sleep(Duration::from_millis(200));
    let obj = pool.read(&good.to_string()).expect("read after idle reap");
    assert_eq!(obj.data, files[0].1);
    let second = pool.process_ids();
    assert!(!second.contains(&first[0]), "空闲进程应被回收换新");
    assert!(
        wait_pid_gone(first[0], Duration::from_secs(5)),
        "被回收的进程应已退出"
    );
    pool.shutdown();
}

// ---------------------------------------------------------------------------
// batch-check 按需池
// ---------------------------------------------------------------------------

#[test]
fn check_pool_is_on_demand() {
    let (f, files) = fixture_with_files("checkpool");
    let good = f.rev_parse(&format!("HEAD:{}", files[0].0));
    let missing = Oid::from_hex(&"b".repeat(40)).expect("40 hex");
    let pool = CatFilePool::open(&f.path);

    pool.read(&good.to_string()).expect("read");
    let content_only = pool.process_ids().len();
    assert_eq!(content_only, 2, "只读内容时不应有 --batch-check 进程");
    pool.check(&good.to_string()).expect("check");
    let with_check = pool.process_ids().len();
    assert_eq!(with_check, 3, "check 应按需新增一个 --batch-check 进程");
    // check 池坏 rev 同样不污染。
    let err = pool.check(&missing.to_string()).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
    let meta = pool.check(&good.to_string()).expect("check after missing");
    assert_eq!(meta.kind, CatFileType::Blob);
    pool.shutdown();
}

// ---------------------------------------------------------------------------
// GixEngine 读路径对接
// ---------------------------------------------------------------------------

#[test]
fn gix_engine_read_paths_use_pool_with_gix_semantics() {
    let (f, files) = fixture_with_files("engine");
    let engine = f.engine();
    let head = f.rev_parse("HEAD");
    let defaults = BlobOptions::default();

    // read_blob（oid）：结果与夹具一致，且池确实启用。
    for (name, content) in files.iter().take(3) {
        let oid = f.rev_parse(&format!("HEAD:{name}"));
        let blob = engine.read_blob(oid, defaults).expect("read_blob");
        assert_eq!(
            blob.data.as_slice(),
            content.as_slice(),
            "read_blob ({name})"
        );
        assert_eq!(blob.oid, oid);
        assert!(!blob.truncated);
    }
    assert!(
        !engine.cat_file_process_ids().is_empty(),
        "read_blob 应已通过 cat-file 池取数"
    );

    // read_blob_by_path：命中 / 缺失 / 目录 / 二进制 / 空文件。
    let blob = engine
        .read_blob_by_path(head, "a.txt", defaults)
        .expect("no error")
        .expect("a.txt exists");
    assert_eq!(blob.data, b"alpha content\n");
    assert_eq!(blob.oid, f.rev_parse("HEAD:a.txt"));
    assert!(
        engine
            .read_blob_by_path(head, "no/such.txt", defaults)
            .expect("no error")
            .is_none(),
        "缺失路径 → None"
    );
    assert!(
        engine
            .read_blob_by_path(head, "sub", defaults)
            .expect("no error")
            .is_none(),
        "目录路径 → None"
    );
    let bin = engine
        .read_blob_by_path(head, "b.bin", defaults)
        .expect("no error")
        .expect("b.bin exists");
    assert!(bin.binary, "含 NUL 应嗅探为二进制");
    assert_eq!(bin.text, None);
    let empty = engine
        .read_blob_by_path(head, "empty.txt", defaults)
        .expect("no error")
        .expect("empty.txt exists");
    assert!(!empty.truncated);
    assert_eq!(empty.total_size, 0);

    // 超限截断：oid 与路径两条入口，语义与 gix 直读一致（不解压内容）。
    let small = BlobOptions { max_bytes: 4096 };
    let big_oid = f.rev_parse("HEAD:big.bin");
    let t = engine
        .read_blob(big_oid, small)
        .expect("read_blob oversize");
    assert!(t.truncated);
    assert_eq!(t.total_size, BIG_SIZE);
    assert!(t.data.is_empty());
    assert!(t.binary);
    let tp = engine
        .read_blob_by_path(head, "big.bin", small)
        .expect("no error")
        .expect("big.bin exists");
    assert!(tp.truncated);
    assert_eq!(tp.total_size, BIG_SIZE);
    assert!(tp.data.is_empty());
    // 全量读大文件（默认 16MiB 上限内）成功。
    let full = engine.read_blob(big_oid, defaults).expect("read big full");
    assert!(!full.truncated);
    assert_eq!(full.total_size, BIG_SIZE);
    assert_eq!(full.data.len(), BIG_SIZE as usize);

    // 语义错误原样透出：missing oid。
    let missing = Oid::from_hex(&"c".repeat(40)).expect("40 hex");
    let err = engine.read_blob(missing, defaults).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
}

#[test]
fn config_validation_rejects_bad_pool_config() {
    let f = Fixture::new("config");
    let cfg = CatFileConfig {
        min_processes: 4,
        max_processes: 2,
        ..CatFileConfig::default()
    };
    let err = CatFilePool::open_with_config(&f.path, cfg).unwrap_err();
    assert_eq!(err.kind, EngineErrorKind::InvalidInput);
}
