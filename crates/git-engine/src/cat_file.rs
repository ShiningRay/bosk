//! 长驻 `git cat-file --batch` / `--batch-check` 子进程池（issue #11，
//! docs/plan.md §6.2「批量读 blob / tree 内容（diff 原料）」）。
//!
//! # 设计
//! - **进程模型**：每个 slot 一个长驻 `git cat-file` 子进程，`--batch`（内容）
//!   与 `--batch-check`（元数据）两组子池。stdout 由每进程一个专用 reader
//!   线程持续泵入 mpsc 通道，请求线程按「无进展超时」逐块收取（阻塞读带
//!   超时的纯 std 实现，无任何新依赖）。
//! - **请求协议**：向 stdin 写一行 `<request>\n`（裸 oid、`<oid>:<path>`、
//!   `<oid>^{tree}`、`HEAD:<path>` 等任意 rev 语法），从 stdout 读一行
//!   `<oid> <type> <size>`；`--batch` 再读恰好 `size` 字节 + 1 个 `\n`。
//!   missing / ambiguous 响应（`<request> missing` / `<request> ambiguous`）
//!   转为 [`EngineErrorKind::ObjectMissing`] / [`EngineErrorKind::InvalidInput`]
//!   且**进程保持同步继续复用**（响应已被完整消费，管道位置对齐）。
//! - **并发**：[`CatFilePool`] Send+Sync；每个进程一次只服务一个请求
//!   （slot 的 io 互斥），空闲 slot 从空闲表检出，全忙时按
//!   [`CatFileConfig::acquire_timeout`] 在 condvar 上等待。
//! - **坏 rev 不污染管道**：missing/ambiguous 响应只有一行，读完整行即对齐；
//!   见 `tests/cat_file_pool.rs::missing_rev_keeps_pipe_in_sync`。
//! - **崩溃重启**：子进程意外退出（写入失败或 EOF）→ 该 slot 立即回收
//!   （kill + wait + join reader），下次调用按 min/max 重新 spawn，
//!   见 `crash_restart_recovers_pool`。
//! - **超时**：[`CatFileConfig::request_timeout`] 是「无进展超时」—— reader
//!   通道在该时间内没有任何新字节即判进程挂起，杀掉并报
//!   [`EngineErrorKind::Timeout`]（总时长不限：大对象流式传输合法）。
//! - **生命周期**：[`CatFilePool::shutdown`] / Drop 杀掉全部子进程（含正在
//!   服务的：child 句柄独立互斥，close 可即时击杀 in-flight）并 join 各
//!   reader 线程，无僵尸无泄漏；空闲 slot 超过 min 且闲置超过
//!   [`CatFileConfig::idle_timeout`] 时在下次检出时回收（惰性缩容）。
//! - **进程树终止（Windows 包装进程）**：Git for Windows 的 `cmd\git.exe`
//!   是「派生 `mingw64\bin\git.exe` 并等待」的包装进程，直接 kill 只灭包装
//!   层、真 git 持有管道继续存活。两层防御：① spawn 前经 `git --exec-path`
//!   解析并校验「真 git」二进制，直接 spawn 它（`Child::id()` 即 worker
//!   pid）；② 子进程挂进 `KILL_ON_JOB_CLOSE` 的 Job Object（纯 kernel32
//!   extern，零新依赖），TerminateJob 一键灭整棵树，句柄关闭兜底全灭。
//!   解析失败回退配置的入口（此时 kill 只保证尽力而为）。Unix 上 exec 直接
//!   替换进程镜像，`Child::kill` 即杀工作进程本身。
//! - **blob 内容缓存**：**刻意不做**——blob 体积无上界，缓存难以设定安全
//!   的内存上限；进程池 + OS 页缓存（pack mmap）已覆盖热路径。
//!
//! # 与 GitEngine 的对接（哪个路径走池）
//! [`crate::GixEngine`] 的 `read_blob` / `read_blob_by_path` 默认走本池
//! （内容/大小先经 `--batch-check`，未超限再 `--batch` 读全量）；池基础设施
//! 故障（git 不在 PATH、超时、进程死亡）自动回退 gix 直读，语义错误
//!（ObjectMissing / InvalidInput）原样透出。其余读路径（stream_commits、
//! commit_details、list_tree、refs、HEAD）仍走 gix。

use std::collections::VecDeque;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{EngineError, EngineErrorKind, EngineResult};
use crate::model::Oid;

/// 协议行的长度上限（header / missing 行远小于此；超限即判协议失步）。
const MAX_LINE_BYTES: usize = 8 * 1024;
/// reader 线程单次 read 的缓冲大小。
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// 同一进程内锁的固定 panic 消息（锁中毒 = 前序线程 panic，直接 panic 传播）。
const LOCK_POISONED: &str = "cat-file pool mutex poisoned";

// ---------------------------------------------------------------------------
// 公开类型
// ---------------------------------------------------------------------------

/// `git cat-file` 解析出的对象类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatFileType {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl CatFileType {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "blob" => Some(Self::Blob),
            "tree" => Some(Self::Tree),
            "commit" => Some(Self::Commit),
            "tag" => Some(Self::Tag),
            _ => None,
        }
    }
}

impl fmt::Display for CatFileType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        };
        f.write_str(name)
    }
}

/// `--batch-check` 元数据：oid、类型、字节数（不含内容）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatFileMeta {
    pub oid: Oid,
    pub kind: CatFileType,
    pub size: u64,
}

/// `--batch` 读到的对象：元数据 + 完整内容（`data.len() == meta.size`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatFileObject {
    pub meta: CatFileMeta,
    pub data: Vec<u8>,
}

/// 池配置（[`CatFilePool::open_with_config`]）。
///
/// 默认值即 plan §6.2 的「每仓库保活 2–4 个」：`--batch` 常驻 2 个、峰值 4 个；
/// `--batch-check` 按需最多 2 个。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatFileConfig {
    /// `--batch` 池保活下限（首次使用时补齐到该数）。
    pub min_processes: usize,
    /// `--batch` 池上限。
    pub max_processes: usize,
    /// `--batch-check` 池上限（min 恒为 0，纯按需）。
    pub max_check_processes: usize,
    /// 等待空闲句柄的时长；超时报 [`EngineErrorKind::Timeout`]。
    pub acquire_timeout: Duration,
    /// 「无进展」超时：单次请求中超过该时长没有收到任何新字节，判子进程
    /// 挂起，杀掉并报 [`EngineErrorKind::Timeout`]（不是总时长上限）。
    pub request_timeout: Duration,
    /// 空闲回收：超过 min 的空闲进程闲置超过该时长后，在下次检出时回收；
    /// `None` 表示永不回收。
    pub idle_timeout: Option<Duration>,
    /// git 可执行文件（默认 PATH 中的 `git`）。
    pub git_binary: String,
}

impl Default for CatFileConfig {
    fn default() -> Self {
        Self {
            min_processes: 2,
            max_processes: 4,
            max_check_processes: 2,
            acquire_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
            idle_timeout: Some(Duration::from_secs(60)),
            git_binary: "git".to_string(),
        }
    }
}

impl CatFileConfig {
    /// 校验配置合法性（`CatFilePool::open_with_config` 自动调用）。
    pub fn validate(&self) -> EngineResult<()> {
        if self.max_processes < self.min_processes {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "validate cat-file config",
                format!(
                    "max_processes {} < min_processes {}",
                    self.max_processes, self.min_processes
                ),
            ));
        }
        if self.max_check_processes == 0 {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "validate cat-file config",
                "max_check_processes must be >= 1",
            ));
        }
        if self.acquire_timeout.is_zero() || self.request_timeout.is_zero() {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "validate cat-file config",
                "acquire_timeout and request_timeout must be non-zero",
            ));
        }
        if self.git_binary.contains(['\0']) {
            return Err(EngineError::new(
                EngineErrorKind::InvalidInput,
                "validate cat-file config",
                "git_binary contains NUL",
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 池入口
// ---------------------------------------------------------------------------

/// 每仓库一个的 cat-file 子进程池（内容池 + 元数据池）。
///
/// Send+Sync；克隆 `Arc<CatFilePool>` 共享同一组进程。Drop 即
/// [`CatFilePool::shutdown`]。
pub struct CatFilePool {
    content: SubPool,
    check: SubPool,
}

impl CatFilePool {
    /// 以默认配置打开池（不立即 spawn：进程在首次使用时按 min 补齐）。
    pub fn open(repo_path: impl AsRef<Path>) -> Self {
        Self::open_with_config(repo_path, CatFileConfig::default())
            .expect("default CatFileConfig is valid")
    }

    /// 以自定义配置打开池；配置非法报 [`EngineErrorKind::InvalidInput`]。
    pub fn open_with_config(repo_path: impl AsRef<Path>, config: CatFileConfig) -> EngineResult<Self> {
        config.validate()?;
        let repo = repo_path.as_ref().to_path_buf();
        Ok(Self {
            content: SubPool::new(
                Mode::Content,
                &repo,
                &config.git_binary,
                config.min_processes,
                config.max_processes,
                config.acquire_timeout,
                config.request_timeout,
                config.idle_timeout,
            ),
            check: SubPool::new(
                Mode::Check,
                &repo,
                &config.git_binary,
                0,
                config.max_check_processes,
                config.acquire_timeout,
                config.request_timeout,
                config.idle_timeout,
            ),
        })
    }

    /// 读对象全量内容（`--batch`）。request 为任意 rev 语法（裸 oid、
    /// `<oid>:<path>`、`<oid>^{tree}`、`HEAD:<path>`），不得含 CR/LF/NUL。
    pub fn read(&self, request: &str) -> EngineResult<CatFileObject> {
        validate_request(request)?;
        self.content.handle(|slot, timeout| read_content(slot, request, timeout))
    }

    /// 只查元数据（`--batch-check`：oid/类型/大小，不解压内容）。
    pub fn check(&self, request: &str) -> EngineResult<CatFileMeta> {
        validate_request(request)?;
        self.check.handle(|slot, timeout| read_meta(slot, request, timeout))
    }

    /// 关闭池：杀掉全部子进程（含正在服务的请求——in-flight 立即失败）、
    /// join 所有 reader 线程；幂等。调用后所有请求报
    /// [`EngineErrorKind::Cancelled`]。
    pub fn shutdown(&self) {
        self.content.close();
        self.check.close();
    }

    /// 仍在运行的子进程数（含正在服务的；诊断用）。
    pub fn live_process_count(&self) -> usize {
        self.content.live_count() + self.check.live_count()
    }

    /// 仍在运行的子进程 pid 列表（诊断与测试用；顺序不定）。
    pub fn process_ids(&self) -> Vec<u32> {
        let mut ids = self.content.process_ids();
        ids.extend(self.check.process_ids());
        ids
    }
}

impl fmt::Debug for CatFilePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatFilePool")
            .field("content_live", &self.content.live_count())
            .field("check_live", &self.check.live_count())
            .finish()
    }
}

impl Drop for CatFilePool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// 子池
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `git cat-file --batch`：header + 内容。
    Content,
    /// `git cat-file --batch-check`：只 header。
    Check,
}

/// 一个长驻子进程的运行时状态。`io` 在请求期间被独占锁住；`child` 独立
/// 互斥，让 [`SubPool::close`] 能即时击杀正在服务的进程。
struct Slot {
    pid: u32,
    io: Mutex<CatFileIo>,
    child: Mutex<Option<Child>>,
    /// 进程树终止器（Windows Job Object；Unix 直接子进程即工作进程）。
    job: SlotJob,
    reader: Mutex<Option<JoinHandle<()>>>,
}

/// Windows：`git` 可能是「派生真 git 的包装进程」（Git for Windows 的
/// `cmd\git.exe`），直接 kill 只杀包装层、真 git 仍持有管道存活。把子进程
/// 挂进带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object：TerminateJob
/// 一键灭整棵树，Job 句柄关闭（含池/宿主异常退出）也兜底全灭。
/// 纯 `kernel32` extern 声明，零新增依赖。Unix 上 exec 直接替换进程镜像，
/// `Child::kill` 即杀工作进程本身。
#[cfg(windows)]
mod job_tree {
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
        fn SetInformationJobObject(job: Handle, class: i32, info: *const core::ffi::c_void, len: u32) -> i32;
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

/// Slot 里的树终止器占位（Unix 上为空：直接子进程即工作进程）。
#[cfg(windows)]
struct SlotJob(Option<job_tree::JobTree>);

#[cfg(windows)]
impl SlotJob {
    fn bind(child: &Child) -> Self {
        Self(job_tree::JobTree::bind(child))
    }

    fn kill_tree(&self) {
        if let Some(job) = &self.0 {
            job.kill_tree();
        }
    }
}

#[cfg(not(windows))]
struct SlotJob;

#[cfg(not(windows))]
impl SlotJob {
    fn bind(_child: &Child) -> Self {
        Self
    }

    fn kill_tree(&self) {}
}

struct CatFileIo {
    stdin: ChildStdin,
    rx: Receiver<ReaderMsg>,
}

struct SubPool {
    inner: Mutex<Inner>,
    cv: Condvar,
}

struct Inner {
    mode: Mode,
    repo: PathBuf,
    git_binary: String,
    /// Windows 上解析出的「真 git」二进制（绕过 cmd\git.exe 包装进程，见
    /// `resolve_direct_git`）；其余平台恒 `None`。`None` = 用配置的入口。
    direct_binary: Option<PathBuf>,
    min: usize,
    max: usize,
    /// 空闲 slot 及其归还时刻（空闲回收依据；只在持本锁时读写）。
    free: VecDeque<(Arc<Slot>, Instant)>,
    /// 全部 spawn 过的 slot（弱引用）；进程 pid 枚举与 close 击杀用。
    registry: Vec<Weak<Slot>>,
    closed: bool,
    acquire_timeout: Duration,
    request_timeout: Duration,
    idle_timeout: Option<Duration>,
}

impl SubPool {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mode: Mode,
        repo: &Path,
        git_binary: &str,
        min: usize,
        max: usize,
        acquire_timeout: Duration,
        request_timeout: Duration,
        idle_timeout: Option<Duration>,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                mode,
                repo: repo.to_path_buf(),
                git_binary: git_binary.to_string(),
                direct_binary: resolve_direct_git(git_binary),
                min,
                max,
                free: VecDeque::new(),
                registry: Vec::new(),
                closed: false,
                acquire_timeout,
                request_timeout,
                idle_timeout,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect(LOCK_POISONED)
    }

    /// 检出一个空闲/新建子进程（独占直至 release/discard）。
    fn acquire(&self) -> EngineResult<Arc<Slot>> {
        let deadline;
        let mut reaps: Vec<Arc<Slot>> = Vec::new();
        let result = {
            let mut guard = self.lock();
            deadline = Instant::now() + guard.acquire_timeout;
            loop {
                if guard.closed {
                    break Err(EngineError::new(
                        EngineErrorKind::Cancelled,
                        "acquire cat-file handle",
                        "pool shut down",
                    ));
                }
                // FIFO：最老的空闲进程先复用（外部击杀的死槽尽快浮出回收）。
                if let Some((slot, idle_at)) = guard.free.pop_front() {
                    if let Some(reap) = Self::reap_if_idle(&mut guard, &slot, idle_at) {
                        reaps.push(reap);
                        continue;
                    }
                    Self::ensure_min(&mut guard);
                    break Ok(slot);
                }
                if Self::live_count_of(&guard) < guard.max {
                    break spawn_slot(&mut guard);
                }
                let now = Instant::now();
                if now >= deadline {
                    break Err(EngineError::new(
                        EngineErrorKind::Timeout,
                        "acquire cat-file handle",
                        format!(
                            "all {} processes busy for {:?}",
                            guard.max, guard.acquire_timeout
                        ),
                    ));
                }
                let (g, _) = self
                    .cv
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .expect(LOCK_POISONED);
                guard = g;
            }
        };
        // 回收在锁外执行（kill/wait/join），不阻塞其他检出。
        for slot in reaps {
            kill_slot(&slot);
        }
        result
    }

    /// 超过 min 且闲置超过 idle_timeout 的空闲 slot → 回收（返回 slot 让
    /// 调用方在锁外 kill）。
    fn reap_if_idle(guard: &mut Inner, slot: &Arc<Slot>, idle_at: Instant) -> Option<Arc<Slot>> {
        let idle_to = guard.idle_timeout?;
        if Self::live_count_of(guard) <= guard.min || idle_at.elapsed() <= idle_to {
            return None;
        }
        Some(slot.clone())
    }

    fn live_count_of(guard: &Inner) -> usize {
        guard
            .registry
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|slot| slot.child.lock().expect(LOCK_POISONED).is_some())
            .count()
    }

    fn live_count(&self) -> usize {
        Self::live_count_of(&self.lock())
    }

    fn process_ids(&self) -> Vec<u32> {
        let mut guard = self.lock();
        guard.registry.retain(|weak| weak.strong_count() > 0);
        guard
            .registry
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|slot| slot.child.lock().expect(LOCK_POISONED).is_some())
            .map(|slot| slot.pid)
            .collect()
    }

    /// 归还 slot 到空闲表（成功请求与「管道仍同步」的语义错误后调用）。
    fn release(&self, slot: Arc<Slot>) {
        let reap = {
            let mut guard = self.lock();
            if guard.closed {
                Some(slot)
            } else {
                guard.free.push_back((slot, Instant::now()));
                self.cv.notify_one();
                Self::ensure_min(&mut guard);
                None
            }
        };
        if let Some(slot) = reap {
            kill_slot(&slot);
        }
    }

    /// 丢弃 slot（基础设施错误：管道已失步或进程死亡），kill + wait + join。
    fn discard(&self, slot: Arc<Slot>) {
        kill_slot(&slot);
        if !self.lock().closed {
            Self::ensure_min(&mut self.lock());
        }
    }

    /// 用独占句柄执行一次请求；按错误类别决定归还还是丢弃。
    fn handle<T>(
        &self,
        f: impl Fn(&Slot, Duration) -> EngineResult<T>,
    ) -> EngineResult<T> {
        let mut slot = self.acquire()?;
        let timeout = self.lock().request_timeout;
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match f(&slot, timeout) {
                Ok(value) => {
                    self.release(slot);
                    return Ok(value);
                }
                Err(err) => {
                    // 语义错误（missing/ambiguous）：响应已完整消费，进程仍
                    // 同步，直接透出；其余（超时/进程死亡/协议失步）丢弃该
                    // 进程。进程死亡类错误换一个新 slot 重试（上限 3 次尝试），
                    // 即「子进程意外退出后，下次调用自动重启并成功」；超时不
                    // 重试——同一个挂起的 git 换进程也会再挂起。
                    if matches!(err.kind, EngineErrorKind::ObjectMissing | EngineErrorKind::InvalidInput)
                    {
                        self.release(slot);
                        return Err(err);
                    }
                    let was_closed = self.lock().closed;
                    self.discard(slot);
                    if was_closed {
                        return Err(EngineError::new(
                            EngineErrorKind::Cancelled,
                            "cat-file request",
                            "pool shut down while request in flight",
                        ));
                    }
                    if err.kind == EngineErrorKind::ProcessFailed && attempt < 3 {
                        slot = self.acquire()?;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    /// 关闭：杀全部子进程（含 in-flight）并 join reader；幂等。
    fn close(&self) {
        let mut guard = self.lock();
        if guard.closed {
            return;
        }
        guard.closed = true;
        guard.free.clear();
        self.cv.notify_all();
        let slots: Vec<Arc<Slot>> = guard.registry.iter().filter_map(Weak::upgrade).collect();
        drop(guard);
        for slot in slots {
            kill_slot(&slot);
        }
    }

    /// 补足保活下限：空闲+存活进程不足 min 时补 spawn（spawn 失败静默跳过，
    /// 池继续按需工作）。
    fn ensure_min(guard: &mut Inner) {
        while Self::live_count_of(guard) < guard.min {
            match spawn_slot(guard) {
                Ok(slot) => {
                    guard.free.push_back((slot, Instant::now()));
                }
                Err(_) => return,
            }
        }
    }
}

/// 终止一个 slot 的子进程并回收资源（可重入：child/reader 已取走则跳过）。
fn kill_slot(slot: &Slot) {
    // 先灭整棵树（Windows：Job 里的包装进程 + 真 git 一起终止），再 wait
    // 直接子进程并 join reader。
    slot.job.kill_tree();
    if let Some(mut child) = slot.child.lock().expect(LOCK_POISONED).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(reader) = slot.reader.lock().expect(LOCK_POISONED).take() {
        let _ = reader.join();
    }
}

// ---------------------------------------------------------------------------
// 子进程
// ---------------------------------------------------------------------------

enum ReaderMsg {
    Chunk(Vec<u8>),
    Eof,
}

/// Windows：从 `<git> --exec-path` 解析「真 git」二进制并校验其可直接运行。
/// Git for Windows 的 `cmd\git.exe` 是「派生 `mingw64\bin\git.exe` 并等待」
/// 的包装进程：直接 kill 只灭包装层，真 git 持有管道继续存活——kill/超时/
/// shutdown 全部失效。绕开包装层后 `Child::id()` 即真 worker pid，kill 与
/// Job 都作用在工作进程上。任一步失败返回 `None`（回退用配置的入口）。
/// status 路径（`crate::status`）同样复用本函数，保持子进程树行为一致。
#[cfg(windows)]
pub(crate) fn resolve_direct_git(git_binary: &str) -> Option<PathBuf> {
    let out = Command::new(git_binary).arg("--exec-path").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let exec = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    // <…>/mingw64/libexec/git-core → 上两级 → <…>/mingw64/bin/git.exe
    let candidate = exec.ancestors().nth(2)?.join("bin").join("git.exe");
    if !candidate.is_file() {
        return None;
    }
    Command::new(&candidate)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .filter(|status| status.success())?;
    Some(candidate)
}

/// Unix 上 exec 直接替换进程镜像，`Child` 即工作进程，无需解析。
#[cfg(not(windows))]
fn resolve_direct_git(_git_binary: &str) -> Option<PathBuf> {
    None
}

fn spawn_slot(guard: &mut Inner) -> EngineResult<Arc<Slot>> {
    let binary: &Path = guard
        .direct_binary
        .as_deref()
        .unwrap_or(Path::new(&guard.git_binary));
    let mut cmd = Command::new(binary);
    cmd.arg("-C").arg(&guard.repo).arg("cat-file");
    match guard.mode {
        Mode::Content => {
            cmd.arg("--batch");
        }
        Mode::Check => {
            cmd.arg("--batch-check");
        }
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|err| {
            EngineError::wrap(
                EngineErrorKind::ProcessFailed,
                "spawn git cat-file",
                format!("{}: {err}", binary.display()),
            )
        })?;
    let pid = child.id();
    let job = SlotJob::bind(&child);
    let stdin = child
        .stdin
        .take()
        .expect("piped stdin was just configured");
    let stdout: ChildStdout = child
        .stdout
        .take()
        .expect("piped stdout was just configured");
    let (tx, rx) = channel::<ReaderMsg>();
    let reader = std::thread::Builder::new()
        .name(format!("cat-file-reader-{pid}"))
        .spawn(move || {
            pump_stdout(stdout, tx);
        })
        .map_err(|err| EngineError::wrap(EngineErrorKind::ProcessFailed, "spawn reader thread", err))?;
    let slot = Arc::new(Slot {
        pid,
        io: Mutex::new(CatFileIo { stdin, rx }),
        child: Mutex::new(Some(child)),
        job,
        reader: Mutex::new(Some(reader)),
    });
    // registry 里的 Weak 不延长 slot 生命周期；顺手压实。
    guard.registry.retain(|weak| weak.strong_count() > 0);
    guard.registry.push(Arc::downgrade(&slot));
    Ok(slot)
}

/// reader 线程主体：把 stdout 泵进通道；进程死亡 / 接收端消失即退出。
fn pump_stdout(mut stdout: ChildStdout, tx: Sender<ReaderMsg>) {
    let mut buf = vec![0u8; READ_CHUNK_BYTES];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(ReaderMsg::Chunk(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = tx.send(ReaderMsg::Eof);
}

// ---------------------------------------------------------------------------
// 请求 / 响应
// ---------------------------------------------------------------------------

fn validate_request(request: &str) -> EngineResult<()> {
    if request.is_empty() {
        return Err(EngineError::new(
            EngineErrorKind::InvalidInput,
            "validate cat-file request",
            "empty request",
        ));
    }
    if request.len() > MAX_LINE_BYTES
        || request.contains(['\n', '\r', '\0'])
    {
        return Err(EngineError::new(
            EngineErrorKind::InvalidInput,
            "validate cat-file request",
            "request must be a single line without CR/LF/NUL under 8 KiB",
        ));
    }
    Ok(())
}

/// 单次响应的装配器：从 reader 通道按「无进展超时」取字节。
struct RespReader<'a> {
    rx: &'a Receiver<ReaderMsg>,
    buf: Vec<u8>,
    pos: usize,
    timeout: Duration,
}

impl<'a> RespReader<'a> {
    fn new(rx: &'a Receiver<ReaderMsg>, timeout: Duration) -> Self {
        Self { rx, buf: Vec::new(), pos: 0, timeout }
    }

    /// 收一块新数据；超时 = 进程挂起，EOF/断开 = 进程死亡。
    fn fill(&mut self) -> EngineResult<()> {
        match self.rx.recv_timeout(self.timeout) {
            Ok(ReaderMsg::Chunk(chunk)) => {
                self.buf.extend_from_slice(&chunk);
                Ok(())
            }
            Ok(ReaderMsg::Eof) => Err(EngineError::new(
                EngineErrorKind::ProcessFailed,
                "cat-file response",
                "child exited (EOF) mid-response",
            )),
            Err(RecvTimeoutError::Timeout) => Err(EngineError::new(
                EngineErrorKind::Timeout,
                "cat-file response",
                format!("no output for {:?} (no-progress timeout)", self.timeout),
            )),
            Err(RecvTimeoutError::Disconnected) => Err(EngineError::new(
                EngineErrorKind::ProcessFailed,
                "cat-file response",
                "reader thread exited before response completed",
            )),
        }
    }

    /// 读一行（不含 `\n`）。
    fn read_line(&mut self) -> EngineResult<Vec<u8>> {
        loop {
            if let Some(nl) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let line = self.buf[self.pos..self.pos + nl].to_vec();
                self.pos += nl + 1;
                return Ok(line);
            }
            if self.buf.len() - self.pos > MAX_LINE_BYTES {
                return Err(EngineError::new(
                    EngineErrorKind::ProcessFailed,
                    "cat-file response",
                    "header line exceeds protocol limit (desync)",
                ));
            }
            self.fill()?;
        }
    }

    /// 精确再读 `n` 字节。
    fn read_bytes(&mut self, n: usize) -> EngineResult<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            if self.pos == self.buf.len() {
                self.fill()?;
                continue;
            }
            let take = (self.buf.len() - self.pos).min(n - out.len());
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
        }
        Ok(out)
    }

    /// 响应必须精确到字节尾：有残余即协议失步（进程不能再复用）。
    fn assert_drained(&mut self) -> EngineResult<()> {
        if self.pos != self.buf.len() {
            return Err(EngineError::new(
                EngineErrorKind::ProcessFailed,
                "cat-file response",
                "unexpected trailing bytes after response (desync)",
            ));
        }
        Ok(())
    }
}

/// 解析一行 header：good → `(oid, kind, size)`；missing/ambiguous → 语义错误。
fn parse_header(line: &[u8], request: &str) -> EngineResult<CatFileMeta> {
    if line == format!("{request} missing").as_bytes() {
        return Err(EngineError::new(
            EngineErrorKind::ObjectMissing,
            "cat-file batch",
            format!("object not found: {request}"),
        ));
    }
    if line == format!("{request} ambiguous").as_bytes() {
        return Err(EngineError::new(
            EngineErrorKind::InvalidInput,
            "cat-file batch",
            format!("ambiguous object spec: {request}"),
        ));
    }
    let text = String::from_utf8_lossy(line);
    let mut parts = text.split_whitespace();
    let (oid_str, kind_str, size_str) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(o), Some(k), Some(s), None) => (o, k, s),
        _ => {
            return Err(EngineError::new(
                EngineErrorKind::ProcessFailed,
                "cat-file response",
                format!("malformed header line: {text:?}"),
            ));
        }
    };
    let oid = Oid::from_hex(oid_str).map_err(|_| {
        EngineError::new(
            EngineErrorKind::ProcessFailed,
            "cat-file response",
            format!("malformed oid in header: {oid_str:?}"),
        )
    })?;
    let kind = CatFileType::parse(kind_str).ok_or_else(|| {
        EngineError::new(
            EngineErrorKind::ProcessFailed,
            "cat-file response",
            format!("unknown object type in header: {kind_str:?}"),
        )
    })?;
    let size = size_str.parse::<u64>().map_err(|_| {
        EngineError::new(
            EngineErrorKind::ProcessFailed,
            "cat-file response",
            format!("malformed size in header: {size_str:?}"),
        )
    })?;
    Ok(CatFileMeta { oid, kind, size })
}

/// 写请求行（进程死亡时写入即失败）。
fn write_request(io: &mut CatFileIo, request: &str) -> EngineResult<()> {
    let stdin = &mut io.stdin;
    stdin
        .write_all(request.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|err| {
            EngineError::wrap(
                EngineErrorKind::ProcessFailed,
                "cat-file request",
                format!("write to child stdin failed: {err}"),
            )
        })
}

fn read_meta(slot: &Slot, request: &str, timeout: Duration) -> EngineResult<CatFileMeta> {
    let mut io = slot.io.lock().expect(LOCK_POISONED);
    write_request(&mut io, request)?;
    let mut rr = RespReader::new(&io.rx, timeout);
    let line = rr.read_line()?;
    let meta = parse_header(&line, request)?;
    rr.assert_drained()?;
    Ok(meta)
}

fn read_content(slot: &Slot, request: &str, timeout: Duration) -> EngineResult<CatFileObject> {
    let mut io = slot.io.lock().expect(LOCK_POISONED);
    write_request(&mut io, request)?;
    let mut rr = RespReader::new(&io.rx, timeout);
    let line = rr.read_line()?;
    let meta = parse_header(&line, request)?;
    let data = rr.read_bytes(usize::try_from(meta.size).map_err(|_| {
        EngineError::new(
            EngineErrorKind::ProcessFailed,
            "cat-file response",
            format!("object too large for this platform: {} bytes", meta.size),
        )
    })?)?;
    // `--batch` 在内容后恰好补一个 `\n`。
    let terminator = rr.read_bytes(1)?;
    if terminator.as_slice() != b"\n" {
        return Err(EngineError::new(
            EngineErrorKind::ProcessFailed,
            "cat-file response",
            "missing newline terminator after content (desync)",
        ));
    }
    rr.assert_drained()?;
    Ok(CatFileObject { meta, data })
}

// ---------------------------------------------------------------------------
// 模块单元测试（协议机制；真实子进程行为在 tests/cat_file_pool.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation() {
        assert!(CatFileConfig::default().validate().is_ok(), "defaults must be valid");
        let cfg = CatFileConfig { max_processes: 1, min_processes: 2, ..CatFileConfig::default() };
        assert_eq!(cfg.validate().unwrap_err().kind, EngineErrorKind::InvalidInput);
        let cfg = CatFileConfig { max_check_processes: 0, ..CatFileConfig::default() };
        assert_eq!(cfg.validate().unwrap_err().kind, EngineErrorKind::InvalidInput);
        let cfg = CatFileConfig {
            request_timeout: Duration::ZERO,
            ..CatFileConfig::default()
        };
        assert_eq!(cfg.validate().unwrap_err().kind, EngineErrorKind::InvalidInput);
        let cfg = CatFileConfig { git_binary: "gi\0t".into(), ..CatFileConfig::default() };
        assert_eq!(cfg.validate().unwrap_err().kind, EngineErrorKind::InvalidInput);
    }

    #[test]
    fn request_validation() {
        assert!(validate_request("0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(validate_request("HEAD:docs/read me.txt").is_ok());
        assert_eq!(validate_request("").unwrap_err().kind, EngineErrorKind::InvalidInput);
        assert_eq!(
            validate_request("oid\nsecond").unwrap_err().kind,
            EngineErrorKind::InvalidInput
        );
        assert_eq!(
            validate_request("oid\r").unwrap_err().kind,
            EngineErrorKind::InvalidInput
        );
        assert_eq!(
            validate_request("oid\0").unwrap_err().kind,
            EngineErrorKind::InvalidInput
        );
        assert_eq!(
            validate_request(&"x".repeat(MAX_LINE_BYTES + 1)).unwrap_err().kind,
            EngineErrorKind::InvalidInput
        );
    }

    #[test]
    fn header_parsing() {
        let req = "0123456789abcdef0123456789abcdef01234567";
        let meta = parse_header(format!("{req} blob 42\n").as_bytes(), req).expect("good header");
        assert_eq!(meta.oid.to_string(), req);
        assert_eq!(meta.kind, CatFileType::Blob);
        assert_eq!(meta.size, 42);

        let err = parse_header(format!("{req} missing").as_bytes(), req).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
        let err = parse_header(format!("{req} ambiguous").as_bytes(), req).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::InvalidInput);
        let err = parse_header(b"junk\n", req).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::ProcessFailed);
        let err = parse_header(format!("{req} blob notanumber").as_bytes(), req).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::ProcessFailed);
        // missing 行与「请求本身以 missing 结尾」不混淆：命中时 git 回的是
        // 解析后的 oid，绝不会是 `<request> missing`（末 token 是数字）。
        let tricky = "HEAD:dir missing";
        let err = parse_header(format!("{tricky} missing").as_bytes(), tricky).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::ObjectMissing);
        let meta =
            parse_header(format!("{} blob 1", "e".repeat(40)).as_bytes(), tricky).expect("found");
        assert_eq!(meta.size, 1);
        assert_eq!(meta.kind, CatFileType::Blob);
    }

    #[test]
    fn response_reader_timeout_and_eof() {
        let (tx, rx) = channel::<ReaderMsg>();
        // 发送端存活但不发数据 → 无进展超时。
        let mut rr = RespReader::new(&rx, Duration::from_millis(50));
        let err = rr.read_line().unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::Timeout);
        // 发送端关闭 → EOF（进程死亡）。
        drop(tx);
        let mut rr = RespReader::new(&rx, Duration::from_millis(50));
        let err = rr.read_line().unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::ProcessFailed);
    }

    #[test]
    fn response_reader_assembles_chunked_line_and_content() {
        let (tx, rx) = channel::<ReaderMsg>();
        let mut rr = RespReader::new(&rx, Duration::from_secs(5));
        let sender = std::thread::spawn(move || {
            tx.send(ReaderMsg::Chunk(b"0123456789abcdef0123456789ab".to_vec())).unwrap();
            tx.send(ReaderMsg::Chunk(b"cdef01234567 blob 5\nhel".to_vec())).unwrap();
            tx.send(ReaderMsg::Chunk(b"lo\ntrailing".to_vec())).unwrap();
        });
        let line = rr.read_line().expect("line");
        let meta = parse_header(&line, "0123456789abcdef0123456789abcdef01234567").expect("header");
        assert_eq!(meta.kind, CatFileType::Blob);
        let data = rr.read_bytes(5).expect("content");
        assert_eq!(data, b"hello");
        assert_eq!(rr.read_bytes(1).expect("lf"), b"\n");
        // 残余 trailing → 必须报失步。
        assert_eq!(rr.assert_drained().unwrap_err().kind, EngineErrorKind::ProcessFailed);
        sender.join().expect("sender thread");
    }
}
