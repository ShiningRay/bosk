//! 带取消的子进程辅助（issue #14）：取消生效、进程树终止、正常退出不受影响。
//!
//! 进程树验证：
//! - Unix：`sh` 以 process_group(0) 成为组长，`sleep` 是孙进程；取消后用
//!   `pgrep -g <pgid>` 断言组内无存活进程（证明树级 kill，而非只杀直接子进程）；
//! - Windows：`cmd /C ping` 的 `ping.exe` 是 cmd 的子进程（ParentProcessId == cmd pid）；
//!   取消后用 PowerShell CIM 查询按父 PID 断言 ping 已终止（证明 `taskkill /T` 生效）。

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use task_scheduler::{
    CancelToken, SubprocessOutcome, run_cancelable, run_cancelable_with_interval,
};

fn silent(mut command: Command) -> Command {
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    command
}

#[cfg(windows)]
fn long_child() -> Command {
    let mut command = Command::new("cmd");
    command.args(["/C", "ping -n 300 127.0.0.1"]);
    silent(command)
}

#[cfg(unix)]
fn long_child() -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 300"]);
    silent(command)
}

/// 另起线程在 150ms 后触发取消（真实并发路径）。
fn canceller_after_150ms(token: &CancelToken) -> thread::JoinHandle<()> {
    let token = token.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        token.cancel();
    })
}

fn expect_cancelled_pid(outcome: SubprocessOutcome) -> u32 {
    match outcome {
        SubprocessOutcome::Cancelled { pid: Some(pid) } => pid,
        other => panic!("应报告取消且带 pid，实际 {other:?}"),
    }
}

#[test]
fn uncancelled_child_exits_normally() {
    let token = CancelToken::new();
    let mut command = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", "exit 7"]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 7"]);
        command
    };
    let outcome =
        run_cancelable_with_interval(&token, &mut command, Duration::from_millis(5)).unwrap();
    match outcome {
        SubprocessOutcome::Exited(status) => assert_eq!(status.code(), Some(7)),
        other => panic!("未取消应正常退出，实际 {other:?}"),
    }
}

#[test]
fn cancel_before_spawn_never_starts_child() {
    let token = CancelToken::new();
    token.cancel();

    let dir = std::env::temp_dir().join(format!("task-scheduler-prespawn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("marker.txt");
    let _ = std::fs::remove_file(&marker);

    let mut command = if cfg!(windows) {
        let mut command = Command::new("cmd");
        command.args(["/C", &format!("type nul > \"{}\"", marker.display())]);
        command
    } else {
        let mut command = Command::new("sh");
        command.args(["-c", &format!(": > \"{}\"", marker.display())]);
        command
    };

    let outcome = run_cancelable(&token, &mut command).unwrap();
    assert!(
        matches!(outcome, SubprocessOutcome::Cancelled { pid: None }),
        "spawn 前已取消：不应产生 pid，实际 {outcome:?}"
    );
    // 观察窗：若 bug 复现，子进程会在启动后立即写标记。
    thread::sleep(Duration::from_millis(150));
    assert!(
        !marker.exists(),
        "取消后不应 spawn 子进程（marker 不应存在）"
    );

    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn cancel_kills_running_child() {
    let token = CancelToken::new();
    let mut command = long_child();
    let canceller = canceller_after_150ms(&token);

    let started = Instant::now();
    let outcome = run_cancelable(&token, &mut command).unwrap();
    let elapsed = started.elapsed();
    canceller.join().unwrap();

    let pid = expect_cancelled_pid(outcome);
    assert!(
        elapsed < Duration::from_secs(20),
        "取消应在远小于子进程寿命（300s）内返回，实际 {elapsed:?}"
    );
    // 直接子进程已由 run_cancelable 内部 wait() 回收；树级验证见下方平台测试。
    let _ = pid;
}

#[cfg(unix)]
#[test]
fn cancel_kills_whole_process_tree_unix() {
    // sh 是组长（process_group(0)），sleep 300 & 是它的孙进程；
    // 组级 kill 后 pgrep -g <pgid> 不应找到任何存活进程。
    let token = CancelToken::new();
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 300 & wait"]);
    let mut command = silent(command);
    let canceller = canceller_after_150ms(&token);

    let outcome = run_cancelable(&token, &mut command).unwrap();
    canceller.join().unwrap();
    let pid = expect_cancelled_pid(outcome);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut gone = false;
    while Instant::now() < deadline {
        let alive = Command::new("pgrep")
            .arg("-g")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(true); // pgrep 不可用时视为存活（测试将以超时失败并给出上下文）
        if !alive {
            gone = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        gone,
        "进程组 {pid} 内不应还有存活进程（sh 与孙进程 sleep 都应被终止）"
    );
}

#[cfg(windows)]
#[test]
fn cancel_kills_whole_process_tree_windows() {
    // cmd 是直接子进程，ping.exe 是它的子进程（ParentProcessId == cmd pid）；
    // taskkill /T 必须连 ping 一起终止。
    let token = CancelToken::new();
    let mut command = long_child();
    let canceller = canceller_after_150ms(&token);

    let outcome = run_cancelable(&token, &mut command).unwrap();
    canceller.join().unwrap();
    let pid = expect_cancelled_pid(outcome);

    let query = format!("(Get-CimInstance Win32_Process -Filter 'ParentProcessId = {pid}').Count");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut gone = false;
    while Instant::now() < deadline {
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &query])
            .output();
        if let Ok(output) = output
            && let Ok(count) = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u32>()
            && count == 0
        {
            gone = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        gone,
        "cmd(pid={pid}) 的子进程（ping.exe）应已被 taskkill /T 终止"
    );
}
