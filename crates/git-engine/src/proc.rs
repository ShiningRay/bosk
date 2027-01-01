//! 子进程树终止与「真 git」解析（crate 内共享机制；issue #11/#27）。
//!
//! # 为什么不用 `task_scheduler::subprocess::run_cancelable`
//! `run_cancelable` 的 Windows 路径是 `taskkill /PID <pid> /T /F`——对本机
//! 「Git for Windows `cmd\git.exe` 包装进程派生真 git」的形态虽然 /T 能按
//! 父子链兜底，但它不暴露 `Child`（stdin/stdout 管道），remote 执行器要
//! 流式解析 `--progress` stderr 就必须自己持有管道；因此这里提供语义等价、
//! 在 Windows 上更强的机制（与 cat-file 池共用同一实现）：
//!
//! - **Windows**：两层防御——
//!   1. [`resolve_direct_git`]：`<git> --exec-path` 解析出 `mingw64\bin`
//!      下的真 git 二进制直接 spawn（`Child::id()` 即工作进程 pid），
//!      绕开 `cmd\git.exe`「派生真 git 并等待」的包装层；
//!   2. [`JobTree`]：子进程挂进 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的
//!      Job Object（纯 kernel32 extern，零新依赖），`TerminateJobObject`
//!      一键灭整棵树（含 git-remote-https 等孙进程），句柄关闭（宿主异常
//!      退出）兜底全灭。
//! - **Unix**：spawn 前 `process_group(0)`（`CommandExt::process_group`），
//!   取消/超时对整组 `kill -9 -<pgid>`（零 libc 依赖，与 task-scheduler
//!   同法），最后 `child.kill() + wait()` 兜底回收，无僵尸。
//!
//! 解析失败（[`resolve_direct_git`] 返回 `None`）回退用配置的入口，此时树
//! 杀退化为 Job/进程组尽力而为——正确性关键路径不受影响。

use std::process::Child;

/// spawn 一个受进程树管控的子进程。
///
/// - **Windows**：普通 spawn 后立即绑 Job Object（见 [`job_tree`]）。子进程
///   在被绑前抢跑派生的孙进程（git → git-remote-http 的真实竞态，本仓实测）
///   不在 Job 内，由 [`TreeGuard::kill`] 的 Toolhelp32 后代快照兜底覆盖；
///   不采用 `CREATE_SUSPENDED` + `NtResumeProcess`（本机实测会让 Git for
///   Windows 的 HTTP 传输子进程在握手后立刻断连）。
/// - **Unix**：`process_group(0)` 让直接子进程成为新进程组组长。
pub(crate) fn spawn_contained(
    command: &mut std::process::Command,
) -> std::io::Result<(Child, TreeGuard)> {
    #[cfg(not(windows))]
    prepare_process_group(command);
    let child = command.spawn()?;
    let tree = TreeGuard::bind(&child);
    Ok((child, tree))
}

/// 一次 spawn 的进程树终止器：Windows 绑 Job Object（见 [`job_tree`]），
/// Unix 无需绑定（进程组即树）。`kill` 幂等，kill 后 `wait` 回收直接子进程。
pub(crate) struct TreeGuard {
    #[cfg(windows)]
    job: Option<job_tree::JobTree>,
}

impl TreeGuard {
    /// spawn 后立即绑定（必须在 `Child` 上任何 wait 之前）。
    pub fn bind(child: &Child) -> Self {
        #[cfg(windows)]
        {
            Self {
                job: job_tree::JobTree::bind(child),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    /// 终止整棵进程树并回收直接子进程（无僵尸；重复调用无害）。
    pub fn kill(&self, child: &mut Child) {
        #[cfg(windows)]
        {
            // 1) 反复快照枚举后代并逐个终止（父进程还活着时 ppid 链完整；
            //    覆盖绑 Job 前抢跑派生的孙进程与 Job 绑定失败的回退路径）。
            let mut killed: Vec<u32> = Vec::new();
            for _ in 0..8 {
                let mut fresh = Vec::new();
                for pid in collect_descendant_pids(child.id()) {
                    if !killed.contains(&pid) {
                        fresh.push(pid);
                    }
                }
                if fresh.is_empty() {
                    break;
                }
                for pid in &fresh {
                    terminate_pid(*pid);
                }
                killed.extend(fresh);
            }
            // 2) Job 一把灭掉仍在 Job 内的全部进程。
            if let Some(job) = &self.job {
                job.kill_tree();
            }
            // 3) 根进程 kill + wait 回收；再兜底扫一遍漏网后代。
            let _ = child.kill();
            let _ = child.wait();
            for pid in collect_descendant_pids(child.id()) {
                terminate_pid(pid);
            }
        }
        #[cfg(not(windows))]
        {
            // Unix：子进程是进程组组长（spawn_contained 里 process_group(0)），
            // 组 kill 才能带走 git-remote-http 等孙进程；否则孙进程仍持有
            // stdout/stderr 管道，读取线程收不到 EOF 会一直阻塞 join。
            let pid = child.id().to_string();
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(format!("-{pid}"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Windows：Toolhelp32 快照枚举 `root` 的全部后代进程 pid（不含自身）。
#[cfg(windows)]
fn collect_descendant_pids(root: u32) -> Vec<u32> {
    type Handle = *mut core::ffi::c_void;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    // SAFETY: 快照句柄来自 CreateToolhelp32Snapshot；PROCESSENTRY32W 按 Win32
    // 布局定义且先写 dw_size；遍历结束（Process32NextW 返回 0）后关闭句柄。
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE as Handle || snapshot.is_null() {
            return Vec::new();
        }
        let mut entries: Vec<(u32, u32)> = Vec::new();
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                entries.push((entry.th32_process_id, entry.th32_parent_process_id));
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        // 广度优先收集后代。
        let mut descendants = Vec::new();
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for &(pid, ppid) in &entries {
                if ppid == parent && pid != root && !descendants.contains(&pid) {
                    descendants.push(pid);
                    frontier.push(pid);
                }
            }
        }
        descendants
    }
}

/// Windows：按 pid 强杀进程（已退出/无权限时静默跳过）。
#[cfg(windows)]
fn terminate_pid(pid: u32) {
    type Handle = *mut core::ffi::c_void;
    const PROCESS_TERMINATE: u32 = 0x0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(handle: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    // SAFETY: OpenProcess 失败返回 NULL（直接跳过）；成功则配对 CloseHandle。
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

/// Unix：spawn 前把子进程设为新进程组组长（组 kill 才能带走孙进程）。
#[cfg(unix)]
fn prepare_process_group(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
pub(crate) mod job_tree {
    //! Windows Job Object 进程树终止器（自 [`crate::cat_file`] 原样上移，
    //! cat-file 池与 remote 执行器共享）。
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr::null_mut;

    type Handle = *mut core::ffi::c_void;
    const JOB_OBJECT_BASIC_LIMIT_INFORMATION: i32 = 2;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    struct BasicLimitInfo {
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
        ui_restrictions_class: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *const core::ffi::c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: i32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// 绑定了子进程的 Job；Drop 关闭句柄（KILL_ON_JOB_CLOSE 兜底）。
    pub struct JobTree {
        handle: Handle,
    }

    // Windows 内核句柄本就跨线程有效（TerminateJobObject 可从任意线程调用）；
    // 池要求 Slot 经 Arc 跨线程共享。
    unsafe impl Send for JobTree {}
    unsafe impl Sync for JobTree {}

    impl JobTree {
        /// 创建 Job 并把 `child` 挂进去；任一步失败返回 `None`（回退为只
        /// kill 直接子进程，不影响正确性关键路径之外的树清理）。
        pub fn bind(child: &Child) -> Option<Self> {
            unsafe {
                let handle = CreateJobObjectW(null_mut(), null_mut());
                if handle.is_null() {
                    return None;
                }
                let mut limits: BasicLimitInfo = std::mem::zeroed();
                limits.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JOB_OBJECT_BASIC_LIMIT_INFORMATION,
                    &limits as *const BasicLimitInfo as *const core::ffi::c_void,
                    std::mem::size_of::<BasicLimitInfo>() as u32,
                ) != 0
                    && AssignProcessToJobObject(handle, child.as_raw_handle()) != 0;
                if ok {
                    Some(Self { handle })
                } else {
                    CloseHandle(handle);
                    None
                }
            }
        }

        /// 终止整棵进程树（幂等；已全灭时为无害调用）。
        pub fn kill_tree(&self) {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for JobTree {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Windows：从 `<git> --exec-path` 解析「真 git」二进制并校验其可直接运行。
/// Git for Windows 的 `cmd\git.exe` 是「派生 `mingw64\bin\git.exe` 并等待」
/// 的包装进程：直接 kill 只灭包装层，真 git 持有管道继续存活——kill/超时/
/// shutdown 全部失效。绕开包装层后 `Child::id()` 即真 worker pid，kill 与
/// Job 都作用在工作进程上。任一步失败返回 `None`（回退用配置的入口）。
/// status 路径（`crate::status`）与 remote 执行器同样复用本函数，保持
/// 子进程树行为一致。
#[cfg(windows)]
pub(crate) fn resolve_direct_git(git_binary: &str) -> Option<std::path::PathBuf> {
    let out = std::process::Command::new(git_binary)
        .arg("--exec-path")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let exec = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    // <…>/mingw64/libexec/git-core → 上两级 → <…>/mingw64/bin/git.exe
    let candidate = exec.ancestors().nth(2)?.join("bin").join("git.exe");
    if !candidate.is_file() {
        return None;
    }
    std::process::Command::new(&candidate)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()
        .filter(|status| status.success())?;
    Some(candidate)
}

/// Unix 上 exec 直接替换进程镜像，`Child` 即工作进程，无需解析。
#[cfg(not(windows))]
pub(crate) fn resolve_direct_git(_git_binary: &str) -> Option<std::path::PathBuf> {
    None
}
