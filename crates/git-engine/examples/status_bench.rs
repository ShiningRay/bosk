//! status 扫描基准（issue #12，docs/plan.md §6.2「status 扫描」）。
//!
//! 测量方法（复现口径）：
//! - 时间：`engine.status_with(backend)` 全链路（CLI 含子进程 spawn + 读全
//!   stdout + 解析；gix 含平台构建 + 双线程扫描 + 映射）。预热（CLI 2 次、
//!   gix 1 次，热 FS 缓存）后测 `--iters` 次，报 min/p50/max。
//! - 内存（进程内）：本示例进程挂计数分配器，每轮扫描前清零、结束后读
//!   峰值（含 gix 内部工作线程的全部堆分配）。
//! - 内存（CLI 子进程）：Windows Job Object（`QueryInformationJobObject`
//!   class 9 → `PeakJobMemoryUsed`，commit charge 峰值，覆盖进程树；单独
//!   spawn 同参数子进程测量，spawn 后立刻挂 Job，进程启动的头几微秒不在
//!   统计窗口内）。CLI 总内存 ≈ 子进程峰值 + 进程内解析峰值，两值分列。
//! - `--compare`：两实现输出按 path 键集合比对（`compare_status_sets`），
//!   列出前 20 条字段级差异。
//!
//! 用法：
//! ```text
//! cargo run --release -p git-engine --example status_bench -- \
//!   --repo C:\path\to\repo [--impl both] [--iters 5] [--compare]
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use git_engine::{
    GitEngine, StatusImpl, StatusState, compare_status_sets, open, parse_porcelain_v2,
};

// ---------------------------------------------------------------------------
// 计数分配器（进程内峰值堆分配）
// ---------------------------------------------------------------------------

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static TRACKING: AtomicBool = AtomicBool::new(false);

struct TrackingAlloc;

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let ptr = System.alloc(layout);
            if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
                let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
                PEAK.fetch_max(now, Ordering::Relaxed);
            }
            ptr
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe {
            if TRACKING.load(Ordering::Relaxed) {
                LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            }
            System.dealloc(ptr, layout)
        }
    }
}

#[global_allocator]
static ALLOC: TrackingAlloc = TrackingAlloc;

/// 跟踪窗口内执行 `f`，返回 (结果, 峰值堆分配 MiB)。
fn tracked<R>(f: impl FnOnce() -> R) -> (R, f64) {
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    TRACKING.store(true, Ordering::Relaxed);
    let out = f();
    TRACKING.store(false, Ordering::Relaxed);
    let peak = PEAK.load(Ordering::Relaxed);
    (out, peak as f64 / (1024.0 * 1024.0))
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.total_cmp(b));
    xs[xs.len() / 2]
}

// ---------------------------------------------------------------------------
// CLI 子进程 Job Object（commit charge 峰值，零依赖 kernel32 extern）
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod job {
    use std::mem;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command, Stdio};
    use std::ptr::null_mut;

    type Handle = *mut core::ffi::c_void;
    const JOBOBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        _pad: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        _pad2: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *const core::ffi::c_void, name: *const u16) -> Handle;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            info_class: i32,
            info: *mut core::ffi::c_void,
            len: u32,
            return_len: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// 绑定了 CLI 子进程树的 Job；Drop 关句柄。
    pub struct ChildJob(Handle);

    impl ChildJob {
        pub fn bind(child: &Child) -> Option<Self> {
            unsafe {
                let handle = CreateJobObjectW(null_mut(), null_mut());
                if handle.is_null() {
                    return None;
                }
                (AssignProcessToJobObject(handle, child.as_raw_handle()) != 0)
                    .then_some(Self(handle))
                    .or_else(|| {
                        CloseHandle(handle);
                        None
                    })
            }
        }

        /// 进程树 commit charge 峰值（字节）。
        pub fn peak_commit_bytes(&self) -> Option<u64> {
            unsafe {
                let mut info: ExtendedLimitInformation = mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.0,
                    JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                    &mut info as *mut ExtendedLimitInformation as *mut core::ffi::c_void,
                    mem::size_of::<ExtendedLimitInformation>() as u32,
                    null_mut(),
                );
                (ok != 0).then_some(info.peak_job_memory_used as u64)
            }
        }
    }

    impl Drop for ChildJob {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// 与生产路径同参数的独立 spawn：读全 stdout 后返回子进程 commit 峰值。
    pub fn measure_child_peak_commit(repo: &std::path::Path) -> Option<(u64, usize)> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .arg("--no-optional-locks")
            .args(["status", "--porcelain=v2", "-z", "--untracked-files=normal"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let job = ChildJob::bind(&child);
        // 读全 stdout（与 status_via_cli 相同的量级）。
        let mut stdout = child.stdout.take()?;
        let mut buf = Vec::new();
        let n = std::io::Read::read_to_end(&mut stdout, &mut buf).ok()?;
        child.wait().ok()?;
        let _ = stdout;
        job.as_ref()
            .and_then(|j| j.peak_commit_bytes())
            .map(|peak| (peak, n))
    }
}

// ---------------------------------------------------------------------------
// 主程序
// ---------------------------------------------------------------------------

fn arg_value(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn git_version() -> String {
    String::from_utf8_lossy(
        &std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default(),
    )
    .trim()
    .to_string()
}

fn main() {
    let repo = arg_value("--repo").expect("--repo <path> required");
    let which = arg_value("--impl").unwrap_or_else(|| "both".into());
    let iters: usize = arg_value("--iters")
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let compare = std::env::args().any(|a| a == "--compare");

    let engine = open(&repo).expect("open repo");
    println!("ENV repo={} git=\"{}\"", repo, git_version());

    let backends: Vec<StatusImpl> = match which.as_str() {
        "gix" => vec![StatusImpl::Gix],
        "cli" => vec![StatusImpl::GitCli],
        _ => vec![StatusImpl::GitCli, StatusImpl::Gix],
    };

    let mut results: Vec<(StatusImpl, Vec<git_engine::StatusEntry>)> = Vec::new();

    for backend in &backends {
        // 预热：CLI 2 次（FS 缓存 + 子进程镜像），gix 1 次。
        let warmups = if matches!(backend, StatusImpl::GitCli) {
            2
        } else {
            1
        };
        for _ in 0..warmups {
            engine.status_with(*backend).expect("warmup status");
        }

        let mut times_ms = Vec::new();
        let mut entries = 0usize;
        let mut inproc_peak_mib = 0f64;
        for _ in 0..iters {
            let start = Instant::now();
            let (out, peak) = tracked(|| engine.status_with(*backend).expect("status"));
            times_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            entries = out.len();
            inproc_peak_mib = inproc_peak_mib.max(peak);
        }

        #[cfg(windows)]
        let child_peak = if matches!(backend, StatusImpl::GitCli) {
            job::measure_child_peak_commit(std::path::Path::new(&repo)).map(|(peak, _bytes)| peak)
        } else {
            None
        };
        #[cfg(not(windows))]
        let child_peak: Option<u64> = None;

        let min = times_ms.iter().cloned().fold(f64::INFINITY, f64::min);
        let p50 = median(times_ms.clone());
        let max = times_ms.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let child_part = match child_peak {
            Some(peak) => format!(" child_peak_commit_mib={:.1}", mib(peak)),
            None => String::new(),
        };
        println!(
            "BENCH backend={:?} iters={iters} min_ms={min:.0} p50_ms={p50:.0} max_ms={max:.0} entries={entries} inproc_alloc_peak_mib={inproc_peak_mib:.1}{child_part}",
            backend_to_name(*backend)
        );
        if compare {
            let (out, _) = tracked(|| engine.status_with(*backend).expect("status"));
            results.push((*backend, out));
        }
    }

    if compare {
        if results.len() == 2 {
            let (a, b) = (&results[0].1, &results[1].1);
            let diff = compare_status_sets(a, b);
            println!(
                "COMPARE cli_entries={} gix_entries={} identical={} only_cli={} only_gix={}",
                a.len(),
                b.len(),
                diff.identical,
                diff.only_in_a.len(),
                diff.only_in_b.len(),
            );
            let show = |e: &git_engine::StatusEntry| {
                format!(
                    "{} [kind={:?} i={:?} w={:?} sub={:?} orig={:?}]",
                    e.path, e.kind, e.index, e.worktree, e.submodule, e.orig_path
                )
            };
            let state = |o: Option<StatusState>| o;
            let _ = state;
            for e in diff.only_in_a.iter().take(20) {
                println!("DIFF cli_only {}", show(e));
            }
            for e in diff.only_in_b.iter().take(20) {
                println!("DIFF gix_only {}", show(e));
            }
            if !diff.is_empty() {
                println!(
                    "NOTE 差异总量 only_cli={} only_gix={}（超过 20 条仅显示前 20）",
                    diff.only_in_a.len(),
                    diff.only_in_b.len()
                );
            }
        } else {
            println!("COMPARE skipped（--compare 需要 --impl both）");
        }
    }
}

fn backend_to_name(b: StatusImpl) -> &'static str {
    match b {
        StatusImpl::GitCli => "cli",
        StatusImpl::Gix => "gix",
    }
}

// 保持 parse_porcelain_v2 在基准进程可用（字段完整性抽查用）。
#[allow(dead_code)]
fn touch_parser() {
    let _ = parse_porcelain_v2(b"");
}
