//! 外部 RSS（working set）采样：零第三方依赖，直接读系统接口。
//!
//! - Windows：kernel32 `K32GetProcessMemoryInfo`（PROCESS_MEMORY_COUNTERS.WorkingSetSize）
//! - Linux：`/proc/<pid>/status` 的 `VmRSS`
//! - macOS：libproc `proc_pidinfo(PROC_PIDTASKINFO)` 的 `pti_resident_size`，失败回退 `ps -o rss=`
//! - 其他平台：返回 None（上层把 RSS 行标为跳过）

/// 当前编译目标是否支持外部 RSS 采样。
pub fn supported() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    ))
}

/// 采样指定进程的常驻内存字节数；进程不存在/无权限返回 None。
pub fn sample_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::sample(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::sample(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::sample(pid)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// 采样并换算为 MiB（1024*1024）。
pub fn sample_rss_mb(pid: u32) -> Option<f64> {
    sample_rss_bytes(pid).map(|bytes| bytes as f64 / (1024.0 * 1024.0))
}

#[cfg(target_os = "linux")]
mod linux_impl {
    pub fn sample(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return kb.checked_mul(1024);
            }
        }
        None
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_VM_READ: u32 = 0x0010;

    pub fn sample(pid: u32) -> Option<u64> {
        let masks = [
            PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
            PROCESS_QUERY_LIMITED_INFORMATION,
        ];
        for mask in masks {
            // SAFETY: 仅调用 Win32 进程内存查询 API；句柄在使用后 CloseHandle。
            unsafe {
                let handle = OpenProcess(mask, 0, pid);
                if handle.is_null() {
                    continue;
                }
                let mut counters: ProcessMemoryCounters = std::mem::zeroed();
                counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
                let ok = K32GetProcessMemoryInfo(handle, &mut counters, counters.cb);
                CloseHandle(handle);
                if ok != 0 && counters.working_set_size > 0 {
                    return Some(counters.working_set_size as u64);
                }
            }
        }
        None
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcTaskInfo {
        pti_virtual_size: u64,
        pti_resident_size: u64,
        pti_total_user: u64,
        pti_total_system: u64,
        pti_threads_user: u64,
        pti_threads_system: u64,
        pti_policy: i32,
        pti_faults: i32,
        pti_pageins: i32,
        pti_cow_faults: i32,
        pti_messages_sent: i32,
        pti_messages_received: i32,
        pti_syscalls_mach: i32,
        pti_syscalls_unix: i32,
        pti_csw: i32,
        pti_threadnum: i32,
        pti_numrunning: i32,
        pti_priority: i32,
    }

    const PROC_PIDTASKINFO: i32 = 4;

    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
    }

    pub fn sample(pid: u32) -> Option<u64> {
        let size = std::mem::size_of::<ProcTaskInfo>() as i32;
        // SAFETY: 传入合法栈缓冲与大小；proc_pidinfo 仅写回该缓冲。
        let mut info: ProcTaskInfo = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            proc_pidinfo(
                pid as i32,
                PROC_PIDTASKINFO,
                0,
                &mut info as *mut ProcTaskInfo as *mut c_void,
                size,
            )
        };
        if ret == size && info.pti_resident_size > 0 {
            return Some(info.pti_resident_size);
        }
        // 回退：ps -o rss= -p <pid>（KiB）。
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        kb.checked_mul(1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_current_process_rss() {
        if !supported() {
            return;
        }
        let bytes = sample_rss_bytes(std::process::id()).expect("current process RSS");
        assert!(bytes > 0, "RSS 应大于 0，收到 {bytes}");
        let mb = sample_rss_mb(std::process::id()).expect("current process RSS MB");
        assert!(mb > 0.0);
    }

    #[test]
    fn nonexistent_pid_is_none_or_zero() {
        if !supported() {
            return;
        }
        // 极不可能是有效进程的 PID；允许 None（Linux/Windows）或 0（个别平台）。
        if let Some(bytes) = sample_rss_bytes(u32::MAX - 7) {
            assert_eq!(bytes, 0);
        }
    }
}
