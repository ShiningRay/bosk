//! 子进程树管控：确保 bench 子进程及其派生的 git 孙进程一并终止（issue #129 实测修复）。
//!
//! 实测问题（2027-01-02 Windows 本机复现）：`ui-workbench --bench` 运行中派生的
//! `git rev-parse --absolute-git-dir` 孙进程继承了 stdout/stderr 管道；runner 仅 kill 直接子进程后，
//! 孙进程未退出（实测孤儿 git 线程挂起 10 分钟以上），管道无 EOF，导致 reader 线程
//! `join()` 永久阻塞、`perf-gate` 卡死（连 soak 都未进入）。本仓 `git-engine/src/proc.rs`
//! 已采用 Job Object + 后代快照 + Unix 进程组方案解决同类问题；本模块在 `perf-gate` 内
//! 用同一机制实现（零新增第三方依赖），并在 runner 侧再加有界 join 兜底。

use std::process::{Child, Command};

/// spawn 前配置子进程隔离（Unix 新建进程组；Windows 无需前置配置）。
pub fn prepare_command(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// 绑定在子进程上的进程树控制器。
pub struct ChildTree {
    #[cfg(windows)]
    job: Option<job::JobHandle>,
}

impl ChildTree {
    pub fn bind(child: &Child) -> Self {
        #[cfg(windows)]
        {
            Self {
                job: job::JobHandle::bind(child),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    /// 终止子进程树并回收直接子进程（幂等；即使直接子进程已退出，也清理遗留孙进程，
    /// 使它们持有的 stdout/stderr 管道写端关闭）。
    pub fn kill_tree_and_wait(&self, child: &mut Child, child_already_exited: bool) {
        #[cfg(windows)]
        {
            // 1) 父进程链仍可用时枚举后代并逐个终止（覆盖绑 Job 前派生或 Job 绑定失败的孙进程）。
            for _ in 0..4 {
                let descendants = collect_descendant_pids(child.id());
                if descendants.is_empty() {
                    break;
                }
                let mut killed_any = false;
                for pid in descendants {
                    if terminate_pid(pid) {
                        killed_any = true;
                    }
                }
                if !killed_any {
                    break;
                }
            }
            // 2) 终止 Job 内全部进程。
            if let Some(job) = &self.job {
                job.kill_tree();
            }
            // 3) 直接子进程 kill + wait。
            if !child_already_exited {
                let _ = child.kill();
                let _ = child.wait();
            }
            // 4) 兜底再扫一遍（PPID 记录仍指向 root pid 的孤儿后代）。
            for pid in collect_descendant_pids(child.id()) {
                let _ = terminate_pid(pid);
            }
        }
        #[cfg(unix)]
        {
            // POSIX 进程组在仍有存活成员时 pgid 不会被复用：组内孙进程存在则组 kill 安全且必要。
            let _ = Command::new("kill")
                .args(["-9", &format!("-{}", child.id())])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if !child_already_exited {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            if !child_already_exited {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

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

    // SAFETY: Toolhelp32 快照句柄配对关闭；结构体按 Win32 x64 布局且先写 dw_size。
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == INVALID_HANDLE_VALUE {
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

#[cfg(windows)]
fn terminate_pid(pid: u32) -> bool {
    type Handle = *mut core::ffi::c_void;
    const PROCESS_TERMINATE: u32 = 0x0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn TerminateProcess(handle: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    // SAFETY: OpenProcess 成功时配对 CloseHandle。
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ok = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        ok
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr::null_mut;

    type Handle = *mut core::ffi::c_void;
    const JOB_OBJECT_BASIC_LIMIT_INFORMATION: i32 = 2;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    // 与 git-engine/src/proc.rs 的 BasicLimitInfo 布局一致（JOB_OBJECT_BASIC_LIMIT_INFORMATION）。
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

    pub struct JobHandle {
        handle: Handle,
    }

    impl JobHandle {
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

        pub fn kill_tree(&self) {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}
