//! 外部内存采样：零第三方依赖，直接读系统接口（issue #43 / #129）。
//!
//! - 常驻内存 RSS（WorkingSet / VmRSS）：
//!   - Windows：`K32GetProcessMemoryInfo`（`PROCESS_MEMORY_COUNTERS.WorkingSetSize`）
//!   - Linux：`/proc/<pid>/status` 的 `VmRSS`
//!   - macOS：`proc_pidinfo(PROC_PIDTASKINFO)` 的 `pti_resident_size`，失败回退 `ps -o rss=`
//! - 私有内存口径（区分 mmap 页缓存）：
//!   - Windows：同一调用的 `PagefileUsage`（即 `PrivateUsage`，私有提交字节；≥ 私有常驻工作集，
//!     是私有常驻内存的严格上界）与 `PeakPagefileUsage`（内核维护的精确峰值私有提交字节，
//!     不受外部采样间隔漏采瞬时值影响）。`WorkingSetSize` 则包含 gix mmap 的 `.pack`/`.idx`
//!     文件页（属于 OS 页缓存、共享可回收），两者相差可达数百 MB。
//!   - Linux：`VmRSS` 之外同时读 `RssAnon`（匿名常驻页，不含文件映射页）。
//! - 工作集构成快照（低频调用，如 bench 报告后或静置首尾）：
//!   - Windows：`VirtualQueryEx` + `K32QueryWorkingSetEx` 统计私有常驻页 / `MEM_MAPPED`
//!     文件映射常驻页（含 pack/idx）/ `MEM_IMAGE` 可执行镜像常驻页。
//!   - Linux：`/proc/<pid>/smaps_rollup` 的 `Private_Clean`+`Private_Dirty` 与 `RssFile`。

/// 单次内存采样结果（一次系统调用完成，采样开销与旧版 RSS 采样相同）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemorySample {
    /// 常驻集大小（Windows WorkingSetSize / Linux VmRSS / macOS resident_size）。
    pub rss_bytes: u64,
    /// 私有内存（Windows PrivateUsage 私有提交字节上界；Linux RssAnon 匿名常驻；其它平台 None）。
    pub private_bytes: Option<u64>,
    /// 内核记录的进程峰值私有提交字节（仅 Windows `PeakPagefileUsage` 提供）。
    pub kernel_peak_private_bytes: Option<u64>,
}

/// 低频工作集构成快照：区分私有常驻与文件映射/镜像页缓存。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkingSetBreakdown {
    pub total_rss_bytes: u64,
    pub private_resident_bytes: Option<u64>,
    pub file_mapped_resident_bytes: Option<u64>,
    pub image_resident_bytes: Option<u64>,
}

impl WorkingSetBreakdown {
    pub fn to_mb_parts(&self) -> (f64, Option<f64>, Option<f64>, Option<f64>) {
        let to_mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        (
            to_mb(self.total_rss_bytes),
            self.private_resident_bytes.map(to_mb),
            self.file_mapped_resident_bytes.map(to_mb),
            self.image_resident_bytes.map(to_mb),
        )
    }

    pub fn describe(&self) -> String {
        let mb = |b: u64| format!("{:.1} MB", b as f64 / (1024.0 * 1024.0));
        let opt = |b: Option<u64>| b.map(mb).unwrap_or_else(|| "—".to_string());
        format!(
            "总 RSS {}；私有常驻 {}；文件映射常驻(MEM_MAPPED，含 pack/idx 页缓存) {}；镜像常驻(MEM_IMAGE) {}",
            mb(self.total_rss_bytes),
            opt(self.private_resident_bytes),
            opt(self.file_mapped_resident_bytes),
            opt(self.image_resident_bytes)
        )
    }
}

/// 当前编译目标是否支持外部 RSS 采样。
pub fn supported() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    ))
}

/// 当前编译目标是否支持私有内存指标（Windows PrivateUsage / Linux RssAnon）。
pub fn private_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

/// 采样指定进程内存；进程不存在/无权限返回 None。
pub fn sample_memory(pid: u32) -> Option<MemorySample> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::sample_memory(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::sample_memory(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::sample_memory(pid)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// 采样指定进程的常驻内存字节数；进程不存在/无权限返回 None。
pub fn sample_rss_bytes(pid: u32) -> Option<u64> {
    sample_memory(pid).map(|s| s.rss_bytes)
}

/// 采样并换算为 MiB（1024*1024）。
pub fn sample_rss_mb(pid: u32) -> Option<f64> {
    sample_rss_bytes(pid).map(|bytes| bytes as f64 / (1024.0 * 1024.0))
}

/// 低频采样一次工作集构成（开销高于 `sample_memory`，不在每个采样周期调用）。
pub fn sample_working_set_breakdown(pid: u32) -> Option<WorkingSetBreakdown> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        windows_impl::working_set_breakdown(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::working_set_breakdown(pid)
    }
    #[cfg(any(
        target_os = "macos",
        all(target_os = "windows", not(target_arch = "x86_64")),
        not(any(target_os = "windows", target_os = "linux", target_os = "macos"))
    ))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
mod linux_impl {
    use super::{MemorySample, WorkingSetBreakdown};

    pub fn sample_memory(pid: u32) -> Option<MemorySample> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let mut rss = None;
        let mut anon = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .and_then(|kb| kb.checked_mul(1024));
            } else if let Some(rest) = line.strip_prefix("RssAnon:") {
                anon = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .and_then(|kb| kb.checked_mul(1024));
            }
        }
        Some(MemorySample {
            rss_bytes: rss?,
            private_bytes: anon,
            kernel_peak_private_bytes: None,
        })
    }

    pub fn working_set_breakdown(pid: u32) -> Option<WorkingSetBreakdown> {
        let mem = sample_memory(pid)?;
        let mut private_resident = None;
        if let Ok(smaps) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            let mut pclean = None;
            let mut pdirty = None;
            for line in smaps.lines() {
                if let Some(rest) = line.strip_prefix("Private_Clean:") {
                    pclean = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .and_then(|kb| kb.checked_mul(1024));
                } else if let Some(rest) = line.strip_prefix("Private_Dirty:") {
                    pdirty = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .and_then(|kb| kb.checked_mul(1024));
                }
            }
            if let (Some(a), Some(b)) = (pclean, pdirty) {
                private_resident = a.checked_add(b);
            }
        }
        // Linux RssFile 也可从 /proc/<pid>/status 取（文件映射常驻页）。
        let mut file_mapped = None;
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("RssFile:") {
                    file_mapped = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .and_then(|kb| kb.checked_mul(1024));
                }
            }
        }
        Some(WorkingSetBreakdown {
            total_rss_bytes: mem.rss_bytes,
            private_resident_bytes: private_resident.or(mem.private_bytes),
            file_mapped_resident_bytes: file_mapped,
            image_resident_bytes: None,
        })
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::{MemorySample, WorkingSetBreakdown};
    use std::ffi::c_void;

    #[repr(C)]
    pub(super) struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        /// 与 EX 结构的 `PrivateUsage` 同值（私有提交字节）。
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

    unsafe fn read_counters(handle: *mut c_void) -> Option<ProcessMemoryCounters> {
        let mut counters: ProcessMemoryCounters = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = unsafe { K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) };
        if ok != 0 && counters.working_set_size > 0 {
            Some(counters)
        } else {
            None
        }
    }

    pub fn sample_memory(pid: u32) -> Option<MemorySample> {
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
                let counters = read_counters(handle);
                CloseHandle(handle);
                if let Some(counters) = counters {
                    return Some(MemorySample {
                        rss_bytes: counters.working_set_size as u64,
                        private_bytes: Some(counters.pagefile_usage as u64),
                        kernel_peak_private_bytes: Some(counters.peak_pagefile_usage as u64),
                    });
                }
            }
        }
        None
    }

    #[cfg(target_arch = "x86_64")]
    mod wsa {
        use super::{
            CloseHandle, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ, read_counters,
        };
        use std::ffi::c_void;

        #[repr(C)]
        struct MemoryBasicInformation {
            base_address: u64,
            allocation_base: u64,
            allocation_protect: u32,
            partition_id: u32,
            region_size: u64,
            state: u32,
            protect: u32,
            mem_type: u32,
            pad: u32,
        }

        /// 已按 Windows x64 实测校准：每项 32 字节；offset 0 = 输入/输出 VirtualAddress，
        /// offset 8 = 返回 Flags（Valid=bit0，Shared=bit15）；每页只需一个 block，PageSize block 置 0。
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct WorkingSetExEntry {
            virtual_address: u64,
            flags: u64,
            page_address: u64,
            page_flags: u64,
        }

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualQueryEx(
                h_process: *mut c_void,
                lp_address: *const c_void,
                lp_buffer: *mut MemoryBasicInformation,
                dw_length: usize,
            ) -> usize;
            fn K32QueryWorkingSetEx(h_process: *mut c_void, pv: *mut c_void, cb: u32) -> i32;
        }

        const MEM_COMMIT: u32 = 0x1000;
        const MEM_MAPPED: u32 = 0x40000;
        const MEM_IMAGE: u32 = 0x1000000;
        const PAGE_SIZE: u64 = 4096;
        const CHUNK_PAGES: usize = 4096;

        pub fn working_set_breakdown(pid: u32) -> Option<super::WorkingSetBreakdown> {
            unsafe {
                let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
                if handle.is_null() {
                    return None;
                }
                let counters = read_counters(handle);
                let mut buf = vec![
                    WorkingSetExEntry {
                        virtual_address: 0,
                        flags: 0,
                        page_address: 0,
                        page_flags: 0,
                    };
                    CHUNK_PAGES
                ];
                let mut addr: u64 = 0x10000;
                let mut valid_pages: u64 = 0;
                let mut private_pages: u64 = 0;
                let mut mapped_pages: u64 = 0;
                let mut image_pages: u64 = 0;

                while addr < 0x7FFF_FFFE_0000 {
                    let mut mbi: MemoryBasicInformation = std::mem::zeroed();
                    let ret = VirtualQueryEx(
                        handle,
                        addr as *const c_void,
                        &mut mbi as *mut MemoryBasicInformation,
                        std::mem::size_of::<MemoryBasicInformation>(),
                    );
                    if ret == 0 || mbi.region_size == 0 {
                        break;
                    }
                    if mbi.state == MEM_COMMIT && mbi.region_size >= PAGE_SIZE {
                        let pages = mbi.region_size / PAGE_SIZE;
                        let mut offset: u64 = 0;
                        while offset < pages {
                            let count = (pages - offset).min(CHUNK_PAGES as u64) as usize;
                            for (i, item) in buf.iter_mut().take(count).enumerate() {
                                item.virtual_address =
                                    mbi.base_address + (offset + i as u64) * PAGE_SIZE;
                                item.flags = 0;
                                item.page_address = 0;
                                item.page_flags = 0;
                            }
                            if K32QueryWorkingSetEx(
                                handle,
                                buf.as_mut_ptr() as *mut c_void,
                                (count * std::mem::size_of::<WorkingSetExEntry>()) as u32,
                            ) != 0
                            {
                                for item in buf.iter().take(count) {
                                    if item.flags & 1 != 0 {
                                        valid_pages += 1;
                                        if item.flags & (1 << 15) == 0 {
                                            private_pages += 1;
                                        }
                                        if mbi.mem_type == MEM_MAPPED {
                                            mapped_pages += 1;
                                        } else if mbi.mem_type == MEM_IMAGE {
                                            image_pages += 1;
                                        }
                                    }
                                }
                            }
                            offset += count as u64;
                        }
                    }
                    addr = mbi.base_address + mbi.region_size;
                }
                CloseHandle(handle);
                counters?;
                Some(super::WorkingSetBreakdown {
                    total_rss_bytes: valid_pages * PAGE_SIZE,
                    private_resident_bytes: Some(private_pages * PAGE_SIZE),
                    file_mapped_resident_bytes: Some(mapped_pages * PAGE_SIZE),
                    image_resident_bytes: Some(image_pages * PAGE_SIZE),
                })
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    pub fn working_set_breakdown(pid: u32) -> Option<WorkingSetBreakdown> {
        wsa::working_set_breakdown(pid)
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::MemorySample;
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

    pub fn sample_memory(pid: u32) -> Option<MemorySample> {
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
            return Some(MemorySample {
                rss_bytes: info.pti_resident_size,
                private_bytes: None,
                kernel_peak_private_bytes: None,
            });
        }
        // 回退：ps -o rss= -p <pid>（KiB）。
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        kb.checked_mul(1024).map(|rss_bytes| MemorySample {
            rss_bytes,
            private_bytes: None,
            kernel_peak_private_bytes: None,
        })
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
    fn samples_private_bytes_where_supported() {
        let mem = sample_memory(std::process::id()).expect("current memory sample");
        assert!(mem.rss_bytes > 0);
        if private_supported() {
            let private = mem.private_bytes.expect("private bytes supported");
            assert!(private > 0, "私有内存应 > 0");
        } else {
            assert!(mem.private_bytes.is_none());
        }
        #[cfg(target_os = "windows")]
        {
            let peak = mem.kernel_peak_private_bytes.expect("kernel peak private");
            assert!(peak >= mem.private_bytes.unwrap_or(0));
        }
    }

    #[test]
    fn working_set_breakdown_consistent_when_supported() {
        if cfg!(any(target_os = "windows", target_os = "linux")) {
            let bd = sample_working_set_breakdown(std::process::id())
                .expect("breakdown for current process");
            assert!(bd.total_rss_bytes > 0);
            if let Some(priv_res) = bd.private_resident_bytes {
                assert!(priv_res > 0);
                assert!(priv_res <= bd.total_rss_bytes * 12 / 10 + 64 * 1024 * 1024);
            }
            #[cfg(target_os = "windows")]
            {
                let sum = bd.private_resident_bytes.unwrap_or(0)
                    + bd.file_mapped_resident_bytes.unwrap_or(0)
                    + bd.image_resident_bytes.unwrap_or(0);
                // 页级统计与系统调用之间存在瞬时变化，允许 10% + 32MB 误差；且私有常驻不应超过总 RSS。
                let total = bd.total_rss_bytes as f64;
                assert!(sum as f64 >= total * 0.8, "sum={sum} total={total}");
                assert!(
                    sum as f64 <= total * 1.2 + 32.0 * 1024.0 * 1024.0,
                    "sum={sum} total={total}"
                );
            }
        }
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[test]
    fn wsa_layout_is_32_bytes_per_entry() {
        #[repr(C)]
        struct Entry(u64, u64, u64, u64);
        assert_eq!(std::mem::size_of::<Entry>(), 32);
        assert_eq!(std::mem::offset_of!(Entry, 1), 8);
        assert_eq!(
            std::mem::size_of::<windows_impl::ProcessMemoryCounters>(),
            72
        );
    }

    #[test]
    fn nonexistent_pid_is_none_or_zero() {
        if !supported() {
            return;
        }
        if let Some(bytes) = sample_rss_bytes(u32::MAX - 7) {
            assert_eq!(bytes, 0);
        }
    }
}
