//! 跨平台等待旧进程退出（带超时与 PID 0 防护）。
//!
//! - Windows：`OpenProcess(PROCESS_SYNCHRONIZE)` 打开进程句柄后 `WaitForSingleObject`，
//!   句柄绑定进程对象本身，不受 PID 复用影响；`ERROR_INVALID_PARAMETER`（进程已退出）视为已退出；
//! - Unix：`kill(pid, 0)` 检查存活（`ESRCH` 视为已退出），Linux 额外识别 `/proc/<pid>/stat`
//!   中的 `Z`/`X`（僵尸/已死但尚未回收）状态，避免父进程未回收时误判仍在运行。

use std::time::{Duration, Instant};

use crate::error::UpdaterError;

/// 等待指定 PID 退出或超时。`pid == 0` 会被拒绝（防止 Unix 下误操作进程组）。
pub fn wait_for_process_exit(pid: u32, timeout: Duration) -> Result<(), UpdaterError> {
    if pid == 0 {
        return Err(UpdaterError::InvalidConfig("wait_pid 不能为 0".to_string()));
    }
    let deadline = Instant::now() + timeout;
    wait_until(pid, deadline, timeout)
}

/// 非阻塞判断进程是否仍存在（Linux 僵尸视为不存在）。
pub fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    platform_exists(pid)
}

#[cfg(windows)]
fn platform_exists(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
    // SAFETY: OpenProcess 只读访问指定 PID 的同步句柄。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle == 0 {
        return false;
    }
    // SAFETY: handle 由 OpenProcess 返回的有效句柄。
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(handle);
    }
    true
}

#[cfg(unix)]
fn platform_exists(pid: u32) -> bool {
    if !unix_pid_alive(pid) {
        return false;
    }
    !linux_pid_is_zombie(pid)
}

#[cfg(windows)]
fn wait_until(pid: u32, deadline: Instant, total_timeout: Duration) -> Result<(), UpdaterError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    // SAFETY: OpenProcess 请求同步等待权限，不继承句柄。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(UpdaterError::Io(err));
    }

    loop {
        let now = Instant::now();
        if now >= deadline {
            // SAFETY: handle 有效且本函数只关闭一次。
            unsafe { CloseHandle(handle) };
            return Err(UpdaterError::ProcessExitTimeout {
                pid,
                waited_secs: total_timeout.as_secs(),
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice_ms = remaining.as_millis().clamp(1, 1000) as u32;
        // SAFETY: handle 为有效进程句柄。
        let rc = unsafe { WaitForSingleObject(handle, slice_ms) };
        if rc == WAIT_OBJECT_0 {
            // SAFETY: 关闭句柄一次。
            unsafe { CloseHandle(handle) };
            return Ok(());
        }
        if rc == WAIT_TIMEOUT {
            continue;
        }
        let err = std::io::Error::last_os_error();
        // SAFETY: 关闭句柄一次。
        unsafe { CloseHandle(handle) };
        return Err(UpdaterError::Io(err));
    }
}

#[cfg(unix)]
fn unix_pid_alive(pid: u32) -> bool {
    // SAFETY: signal=0 不发送信号，仅做权限与存在性检查；pid > 0 已在调用前保证。
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.raw_os_error() != Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn linux_pid_is_zombie(pid: u32) -> bool {
    let path = format!("/proc/{pid}/stat");
    if let Ok(stat) = std::fs::read_to_string(path)
        && let Some(rparen) = stat.rfind(')')
    {
        let after = stat[rparen + 1..].trim_start();
        if let Some(state) = after.chars().next() {
            return state == 'Z' || state == 'X';
        }
    }
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn linux_pid_is_zombie(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn wait_until(pid: u32, deadline: Instant, total_timeout: Duration) -> Result<(), UpdaterError> {
    loop {
        if !unix_pid_alive(pid) || linux_pid_is_zombie(pid) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(UpdaterError::ProcessExitTimeout {
                pid,
                waited_secs: total_timeout.as_secs(),
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
