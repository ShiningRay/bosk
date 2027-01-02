//! Diff 视图整合（issue #19 / docs/plan.md §6.3.2、§6.4）：底 dock
//! [`crate::panels::DiffPanel`] 的真实内容实现。
//!
//! # 数据流（0 主线程 IO）
//!
//! `CommitListPanel`（#18）选中 commit → [`SelectionHub`] 广播
//! （commit oid + 首父 + subject）→ [`DiffPanelView`] 泵（≤10ms）取走 →
//! 经 [`DiffBridge`] 在会话调度器（Interactive 优先级）上发起两个流水线：
//!
//! 1. **文件列表**（毫秒级）：`git diff-tree -r --numstat -M -z`（argv 数组，
//!    绝不拼 shell 字符串）→ [`parse_numstat_z`] → [`FileListPayload`]；
//! 2. **Diff**：小 commit 一次性 `git diff-tree -p -M -U3` 全量 patch →
//!    后台双解析（diff-core [`diff_core::parse_patch`] 出统计/降级判定 +
//!    GPUI Kit [`DiffFile::parse`] 出渲染结构）→ `DiffState::set_files`；
//!    大 commit（> [`DIFF_DEGRADE_MAX_BYTES`]）→ 有界流式读满即 kill 子进程
//!    （[`run_git_bounded`]），载荷为 [`PatchContent::TooLarge`] → 面板转入
//!    **惰性模式**：文件列表照旧，点选文件再按需拉单文件 patch。
//!
//! # 取消旧任务（plan §6.3.2 epoch 令牌）
//!
//! 两条流水线各挂一个 viewmodels [`DiffModel`]（LatestSlot epoch）：
//! 快速连续切换 commit / 文件时，`DiffModel::request` 使旧 epoch 失效、
//! 旧任务句柄被替换（drop 即取消，`task_scheduler::kill_tree` 终止 git
//! 进程树）；旧结果即使算完也因 `LatestSlot::is_current` 不投递。
//!
//! # 大 diff 降级（issue #19）
//!
//! - patch 总量 > 20 MiB → [`PatchContent::TooLarge`]（后台渐进有界读，
//!   不阻塞滚动；UI 先出骨架屏）；
//! - 单行 > 20k 字符 → [`PatchAnalysis::plain_lines`] → 纯行 diff
//!   （关词级内联与语法高亮）；
//! - 二进制文件 → 直接提示卡（不发子进程）。
//!
//! # 数据源选型（git CLI 子进程）
//!
//! `GitEngine` trait（#11 正被另一分支扩展）没有「变更文件列表 / 递归树
//! diff」API；用 `list_tree` 自拼递归树 diff 无 rename/二进制检测且多轮
//! 引擎往返。CLI `git diff-tree` 是权威实现（rename、mode、二进制、C 风格
//! 路径引号一步到位），argv 数组 + `GIT_TERMINAL_PROMPT=0` + 取消/超时
//! kill 进程树（[`run_git_bounded`]）。解析复用 diff-core patch 解析。
//!
//! # 生命周期（不泄漏）
//!
//! 每仓库标签一份 [`DiffBridge`]（hub + 两个模型 + LRU 缓存），经
//! [`crate::commit_graph::SessionEntry`] 随 DockArea 注入；面板持有的任务
//! 句柄 drop 即取消在跑任务；窗口关闭 → 注册表 detach → 会话 drop →
//! 调度器关停（viewmodels drop 语义）。

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use diff_core::FilePatch;
use git_engine::Oid;
use gpui_kit::component::button::Button;
use gpui_kit::component::diff::{
    Diff, DiffEvent, DiffFile, DiffInlineUnit, DiffLinePosition, DiffMode, DiffSide, DiffState,
};
use gpui_kit::component::dock::DockArea;
use gpui_kit::component::list::{List, ListState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, WeakEntity, Window, div, px, rgb,
};
use task_scheduler::{CancelToken, Priority, Scheduler, TaskHandle};
use viewmodels::{DiffModel, DiffState as VmDiffState, DiffTarget};

use crate::commit_graph::CommitGraphSession;
use crate::virtual_list::{RowProvider, VirtualListDelegate, virtual_list_state};

/// patch 总量超过该字节数即降级（issue #19：>20MB）。
pub const DIFF_DEGRADE_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// 单行超过该字符数即降级为纯行 diff（issue #19：>20k 字符）。
pub const DIFF_DEGRADE_MAX_LINE_LEN: usize = 20_000;
/// git 子进程预算（超时 kill 进程树）。
pub const GIT_BUDGET: Duration = Duration::from_secs(15);
/// 面板泵轮询间隔（hub + 两个模型 revision 观测）。
pub const DIFF_PUMP_INTERVAL: Duration = Duration::from_millis(10);
/// patch 缓存条目上限（LRU）。
pub const DIFF_CACHE_MAX_ENTRIES: usize = 32;
/// patch 缓存字节上限（LRU）。
pub const DIFF_CACHE_MAX_PATCH_BYTES: u64 = 64 * 1024 * 1024;
/// 有界流式读的中止余量（读满 20MiB + 余量即 kill）。
// （读上限直接用 DIFF_DEGRADE_MAX_BYTES；无需额外余量。）
/// git 子进程取消/超时轮询间隔。
const GIT_POLL: Duration = Duration::from_millis(2);
/// diff 面板文件列表列宽（逻辑像素）。
const FILE_LIST_WIDTH: f32 = 240.0;
/// 文件列表行高（逻辑像素）。
const FILE_ROW_HEIGHT: f32 = 24.0;

fn ms_since(t0: Instant) -> f64 {
    t0.elapsed().as_secs_f64() * 1000.0
}

// ---------------------------------------------------------------------------
// 选中广播桥：CommitListPanel → DiffPanel（跨面板解耦，无 GPUI 实体依赖）
// ---------------------------------------------------------------------------

/// 一次 commit 选中消息（Commit Graph 点击 / 跳转时发布）。
#[derive(Clone, Debug, PartialEq)]
pub struct CommitSelection {
    /// 广播代数（单调递增；DiffPanel 用它过滤旧消息）。
    pub generation: u64,
    /// 选中的 commit。
    pub oid: Oid,
    /// 首父提交（根提交为 None）——diff 的 base。
    pub base: Option<Oid>,
    /// 提交主题（面板标题透出）。
    pub subject: String,
}

#[derive(Debug, Default)]
struct HubInner {
    generation: u64,
    latest: Option<CommitSelection>,
    /// 请求 Diff 定位到的文件路径（文件历史 / Blame 联动用）。
    file: Option<String>,
}

/// 选中 commit 的广播桥（一个仓库标签一份；cheap clone）。
///
/// 写端：Commit Graph 的行点击 / 跳转回调（无 GPUI cx 也可写）；
/// 读端：DiffPanel 泵以 `take_if_newer` 取走最新一条（≤10ms 延迟）。
#[derive(Clone, Debug, Default)]
pub struct SelectionHub(Arc<Mutex<HubInner>>);

impl SelectionHub {
    /// 发布一次选中（返回新代数）。subject 任意；base 为首父。
    pub fn publish(&self, oid: Oid, base: Option<Oid>, subject: impl Into<String>) -> u64 {
        self.publish_impl(oid, base, subject.into(), None, true)
    }

    /// 发布一次选中并附带要定位的文件路径（文件历史点击条目 → Diff 选中
    /// 该 commit 并定位到该文件）。
    pub fn publish_file(
        &self,
        oid: Oid,
        base: Option<Oid>,
        subject: impl Into<String>,
        file: impl Into<String>,
    ) -> u64 {
        self.publish_impl(oid, base, subject.into(), Some(file.into()), false)
    }

    fn publish_impl(
        &self,
        oid: Oid,
        base: Option<Oid>,
        subject: String,
        file: Option<String>,
        preserve_same_file: bool,
    ) -> u64 {
        let mut inner = self.0.lock().expect("selection hub mutex poisoned");
        let file = if preserve_same_file
            && inner
                .latest
                .as_ref()
                .is_some_and(|latest| latest.oid == oid && latest.base == base)
        {
            inner.file.clone()
        } else {
            file
        };
        inner.generation += 1;
        inner.latest = Some(CommitSelection {
            generation: inner.generation,
            oid,
            base,
            subject,
        });
        inner.file = file;
        inner.generation
    }

    /// 当前代数（无任何发布时为 0）。
    pub fn generation(&self) -> u64 {
        self.0
            .lock()
            .expect("selection hub mutex poisoned")
            .generation
    }

    /// 取走比 `last_seen` 新的选中（有则回填 `last_seen`）。
    pub fn take_if_newer(&self, last_seen: &mut u64) -> Option<CommitSelection> {
        self.take_if_newer_with_file(last_seen).map(|(sel, _)| sel)
    }

    /// 取走比 `last_seen` 新的选中以及附带的目标文件路径。
    pub fn take_if_newer_with_file(
        &self,
        last_seen: &mut u64,
    ) -> Option<(CommitSelection, Option<String>)> {
        let inner = self.0.lock().expect("selection hub mutex poisoned");
        if inner.generation > *last_seen {
            *last_seen = inner.generation;
            inner
                .latest
                .clone()
                .map(|selection| (selection, inner.file.clone()))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// git CLI 子进程（argv 数组；取消/超时 kill 进程树；stdout 有界流式读）
// ---------------------------------------------------------------------------

/// [`run_git_bounded`] 的错误。
#[derive(Debug)]
pub enum GitRunError {
    /// 任务被取消（epoch 令牌触发；进程树已被终止）。
    Cancelled,
    /// 超出预算（进程树已被终止）。
    Timeout(Duration),
    /// git 以非零码退出。
    Failed { args: String, stderr: String },
    /// 进程未能启动。
    Spawn(std::io::Error),
}

impl fmt::Display for GitRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "git 任务已被取消"),
            Self::Timeout(budget) => write!(f, "git 子进程超时（预算 {budget:?}，已 kill 进程树）"),
            Self::Failed { args, stderr } => write!(f, "`{args}` 失败：{stderr}"),
            Self::Spawn(e) => write!(f, "无法启动 git：{e}"),
        }
    }
}

impl std::error::Error for GitRunError {}

/// 在 `repo` 里运行 git（argv 数组，绝不拼 shell 字符串）。
///
/// - `GIT_TERMINAL_PROMPT=0` / `GIT_OPTIONAL_LOCKS=0`：后台执行绝不卡终端
///   提示、不写可选锁（plan §8 R5）；
/// - stdout 由独立线程**有界流式**读取（读满 `max_bytes` 置截断位并停止
///   排空，主轮询随即 kill 进程树）——20MB 级大 diff 不会阻塞主线程、
///   不会无界吃内存；stderr 由独立线程排空（错误消息用）；
/// - 每 2ms 观察一次「退出 / 取消 / 超时 / 截断」，取消与超时都
///   `kill_tree` 终止整棵进程树并回收子进程。
///
/// 返回 `(stdout 字节, 是否被 max_bytes 截断)`；截断时数据可用但**不完整**
/// （调用方据此降级，不得当作完整输出解析）。
pub fn run_git_bounded(
    repo: &Path,
    args: &[&str],
    token: &CancelToken,
    budget: Duration,
    max_bytes: u64,
) -> Result<(Vec<u8>, bool), GitRunError> {
    let started = Instant::now();
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for a in args {
        cmd.arg(a);
    }
    let args_label = format!("git {}", args.join(" "));
    let mut child = cmd.spawn().map_err(GitRunError::Spawn)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    // 截断标志：读满 max_bytes 时由读取线程置位，主轮询据此 kill。
    let truncated = Arc::new(AtomicBool::new(false));
    let out_thread = {
        let truncated = Arc::clone(&truncated);
        std::thread::Builder::new()
            .name("bosk-git-stdout".into())
            .spawn(move || {
                use std::io::Read as _;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 64 * 1024];
                let mut reader = stdout;
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let room =
                                max_bytes.saturating_sub(buf.len() as u64).min(n as u64) as usize;
                            buf.extend_from_slice(&chunk[..room]);
                            if buf.len() as u64 >= max_bytes {
                                // 有界读满：停止排空（子进程可能阻塞在管道写，
                                // 由主轮询 kill）；数据可用但已截断。
                                truncated.store(true, AtomicOrdering::Release);
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                buf
            })
            .expect("spawn stdout reader")
    };
    let err_thread = std::thread::Builder::new()
        .name("bosk-git-stderr".into())
        .spawn(move || {
            use std::io::Read as _;
            let mut stderr = stderr;
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
        .expect("spawn stderr reader");

    let outcome: Result<(), GitRunError> = loop {
        match child.try_wait() {
            Ok(Some(_status)) => break Ok(()),
            Ok(None) => {}
            Err(e) => break Err(GitRunError::Spawn(e)),
        }
        if truncated.load(AtomicOrdering::Acquire) {
            task_scheduler::kill_tree(&mut child);
            break Ok(());
        }
        if token.is_cancelled() {
            task_scheduler::kill_tree(&mut child);
            break Err(GitRunError::Cancelled);
        }
        let elapsed = started.elapsed();
        if elapsed > budget {
            task_scheduler::kill_tree(&mut child);
            break Err(GitRunError::Timeout(budget));
        }
        std::thread::sleep(GIT_POLL);
    };

    let out = out_thread.join().unwrap_or_default();
    let stderr_text = err_thread.join().unwrap_or_default();
    let was_truncated = truncated.load(AtomicOrdering::Acquire);
    let Err(cancel_or_timeout) = outcome else {
        if was_truncated {
            // 有界读满即 kill：数据可用但不完整（截断位已表达）。
            return Ok((out, true));
        }
        // 进程自行退出：非零码视为失败（stderr 透出）。try_wait 已成功过，
        // std 会缓存已回收的退出状态，wait() 返回同一状态。
        return match child.wait() {
            Ok(status) if status.success() => Ok((out, false)),
            Ok(_) => Err(GitRunError::Failed {
                args: args_label,
                stderr: stderr_text,
            }),
            Err(e) => Err(GitRunError::Spawn(e)),
        };
    };
    Err(cancel_or_timeout)
}

/// [`run_git_bounded`] 到字符串错误的桥（diff 载荷闭包的错误类型是 String）。
fn git_error_string(err: GitRunError) -> String {
    err.to_string()
}

// ---------------------------------------------------------------------------
// numstat -z 解析
// ---------------------------------------------------------------------------

/// 变更文件列表的一行（numstat 级元数据；毫秒级可得的「文件列表/树」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// 目标路径（正斜杠分隔；rename 时为新路径）。
    pub path: String,
    /// rename/copy 的原路径（否则 None）。
    pub old_path: Option<String>,
    /// 新增行数；binary 时为 None。
    pub added: Option<u32>,
    /// 删除行数；binary 时为 None。
    pub deleted: Option<u32>,
    /// 二进制文件（numstat 的 `-`）。
    pub binary: bool,
}

/// 解析 `git diff-tree -r --numstat -z` 输出。
///
/// `-z` 格式：条目以 NUL 结尾；普通条目 `add\tdelete\tpath`；rename/copy
/// 条目 `add\tdelete\t\0old\0new`；binary 行数列是 `-`。路径不引号
/// （非 UTF-8 字节按 lossy 解码）。
pub fn parse_numstat_z(bytes: &[u8]) -> Result<Vec<ChangedFile>, String> {
    let text = String::from_utf8_lossy(bytes);
    let mut fields = text.split('\0');
    let mut files = Vec::new();
    while let Some(entry) = fields.next() {
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, '\t');
        let (add, del, path_field) = match (parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(d), Some(p)) => (a, d, p),
            _ => return Err(format!("numstat 条目格式异常：{entry:?}")),
        };
        let binary = add == "-" || del == "-";
        let (added, deleted) = if binary {
            (None, None)
        } else {
            let added = add
                .parse()
                .map_err(|_| format!("numstat 新增行数非法：{add:?}"))?;
            let deleted = del
                .parse()
                .map_err(|_| format!("numstat 删除行数非法：{del:?}"))?;
            (Some(added), Some(deleted))
        };
        if path_field.is_empty() {
            // rename/copy：紧随其后两个 NUL 字段是 old、new。
            let old = fields.next().unwrap_or_default();
            let new = fields.next().unwrap_or_default();
            if old.is_empty() || new.is_empty() {
                return Err(format!("numstat rename 条目缺路径：{entry:?}"));
            }
            files.push(ChangedFile {
                path: new.to_string(),
                old_path: Some(old.to_string()),
                added,
                deleted,
                binary,
            });
        } else {
            files.push(ChangedFile {
                path: path_field.to_string(),
                old_path: None,
                added,
                deleted,
                binary,
            });
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// patch 分析（diff-core 解析产物 → 统计 / 降级判定）
// ---------------------------------------------------------------------------

/// 单文件 patch 元数据（diff-core 解析统计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub path: String,
    pub added: usize,
    pub deleted: usize,
    pub is_new: bool,
    pub is_deleted: bool,
    pub is_binary: bool,
    /// 该文件所有 patch 行（含上下文）的最大字符数。
    pub max_line_len: usize,
    pub hunks: usize,
}

/// 整份 patch 的分析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchAnalysis {
    pub metas: Vec<FileMeta>,
    /// 全部行中的最大字符数。
    pub max_line_len: usize,
    /// 任一行 > [`DIFF_DEGRADE_MAX_LINE_LEN`] → 纯行 diff。
    pub plain_lines: bool,
}

/// 分析 diff-core 解析出的 patch（统计 + 降级判定；纯函数）。
pub fn analyze_core_patch(files: &[FilePatch]) -> PatchAnalysis {
    let mut metas = Vec::with_capacity(files.len());
    let mut max_len = 0usize;
    for f in files {
        let mut added = 0usize;
        let mut deleted = 0usize;
        let mut file_max = 0usize;
        for hunk in &f.hunks {
            for line in &hunk.lines {
                match line.kind {
                    diff_core::LineKind::Addition => added += 1,
                    diff_core::LineKind::Deletion => deleted += 1,
                    diff_core::LineKind::Context => {}
                }
                file_max = file_max.max(line.content.chars().count());
            }
        }
        max_len = max_len.max(file_max);
        metas.push(FileMeta {
            path: f.target_path().unwrap_or_default().to_string(),
            added,
            deleted,
            is_new: f.is_new_file,
            is_deleted: f.is_deleted,
            is_binary: f.is_binary,
            max_line_len: file_max,
            hunks: f.hunks.len(),
        });
    }
    PatchAnalysis {
        metas,
        max_line_len: max_len,
        plain_lines: max_len > DIFF_DEGRADE_MAX_LINE_LEN,
    }
}

/// 已解析的 unified patch（diff-core 统计 + GPUI Kit 渲染结构）。
///
/// PR diff（#66）复用 diff-core 的 patch 解析与 Diff 组件：后台线程把 GitHub
/// files API 的 patch 片段合成为 unified diff 后调用 [`ParsedPatch::parse`]，
/// UI 侧经 [`AppDiff::set_parsed`] 装载；类型保持在 diff_view 模块内（R1 隔离）。
#[derive(Clone)]
pub struct ParsedPatch {
    files: Arc<Vec<DiffFile>>,
    pub meta: Arc<Vec<FileMeta>>,
    /// 单行超过 [`DIFF_DEGRADE_MAX_LINE_LEN`] → 纯行 diff 降级。
    pub plain_lines: bool,
    pub patch_bytes: u64,
}

impl ParsedPatch {
    /// 解析 unified diff 文本（与 `load_patch_payload` 同一双解析路径）。
    pub fn parse(text: &str) -> Result<Self, String> {
        let core_files =
            diff_core::parse_patch(text).map_err(|e| format!("diff-core 解析 patch 失败：{e}"))?;
        let analysis = analyze_core_patch(&core_files);
        let gpui_files =
            DiffFile::parse(text).map_err(|e| format!("GPUI Kit 解析 patch 失败：{e}"))?;
        Ok(Self {
            files: Arc::new(gpui_files),
            meta: Arc::new(analysis.metas),
            plain_lines: analysis.plain_lines,
            patch_bytes: text.len() as u64,
        })
    }

    pub fn file_count(&self) -> usize {
        self.meta.len()
    }

    pub fn hunk_count(&self) -> usize {
        self.meta.iter().map(|meta| meta.hunks).sum()
    }
}

// ---------------------------------------------------------------------------
// 载荷类型（DiffModel 泛型参数）
// ---------------------------------------------------------------------------

/// 文件列表流水线的载荷。
#[derive(Debug, Clone)]
pub struct FileListPayload {
    pub commit: Oid,
    pub base: Option<Oid>,
    pub files: Arc<Vec<ChangedFile>>,
    /// git 子进程耗时（毫秒）；缓存命中为 0。
    pub load_ms: f64,
    pub from_cache: bool,
}

/// Diff 流水线的载荷。
#[derive(Clone)]
pub struct PatchPayload {
    pub target: DiffTarget,
    pub content: PatchContent,
    /// git 子进程耗时（毫秒）。
    pub load_ms: f64,
    /// 两次解析（diff-core + GPUI Kit）耗时（毫秒）。
    pub parse_ms: f64,
    pub from_cache: bool,
}

/// patch 载荷内容。
#[derive(Clone)]
pub enum PatchContent {
    /// 整个 commit 的 patch 已解析（小 commit 急切路径）。
    FullCommit {
        /// GPUI Kit 解析产物（渲染输入）。
        files: Arc<Vec<DiffFile>>,
        /// diff-core 解析产物（统计 / 降级判定）。
        meta: Arc<Vec<FileMeta>>,
        patch_bytes: u64,
        /// 单行超长 → 纯行 diff。
        plain_lines: bool,
    },
    /// 单文件 patch 已解析（大 commit 惰性路径）。
    SingleFile {
        path: String,
        files: Arc<Vec<DiffFile>>,
        meta: Arc<Vec<FileMeta>>,
        patch_bytes: u64,
        plain_lines: bool,
    },
    /// patch 超过 [`DIFF_DEGRADE_MAX_BYTES`] → 降级（有界读满即 kill；
    /// 面板转惰性模式：文件列表照旧，点选文件再按需加载）。
    TooLarge { bytes_read: u64 },
}

// ---------------------------------------------------------------------------
// 缓存（LRU：文件列表 + patch）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CacheKey {
    List { commit: Oid, base: Option<Oid> },
    Patch { commit: Oid, file: Option<String> },
}

struct ListCacheEntry {
    files: Arc<Vec<ChangedFile>>,
    load_ms: f64,
}

struct PatchCacheEntry {
    content: PatchContent,
    load_ms: f64,
    parse_ms: f64,
    bytes: u64,
}

#[derive(Default)]
struct DiffCache {
    lists: HashMap<CacheKey, ListCacheEntry>,
    patches: HashMap<CacheKey, PatchCacheEntry>,
    order: VecDeque<CacheKey>,
    max_entries: usize,
    max_patch_bytes: u64,
    patch_bytes: u64,
}

impl DiffCache {
    fn new(max_entries: usize, max_patch_bytes: u64) -> Self {
        Self {
            max_entries,
            max_patch_bytes,
            ..DiffCache::default()
        }
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn evict(&mut self) {
        while self.order.len() > self.max_entries
            || (self.patch_bytes > self.max_patch_bytes && self.order.len() > 1)
        {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            match &key {
                CacheKey::List { .. } => {
                    self.lists.remove(&key);
                }
                CacheKey::Patch { .. } => {
                    if let Some(entry) = self.patches.remove(&key) {
                        self.patch_bytes = self.patch_bytes.saturating_sub(entry.bytes);
                    }
                }
            }
        }
    }

    fn get_list(&mut self, commit: Oid, base: Option<Oid>) -> Option<(Arc<Vec<ChangedFile>>, f64)> {
        let key = CacheKey::List { commit, base };
        let hit = self
            .lists
            .get(&key)
            .map(|e| (Arc::clone(&e.files), e.load_ms));
        if hit.is_some() {
            self.touch(&key);
        }
        hit
    }

    fn insert_list(
        &mut self,
        commit: Oid,
        base: Option<Oid>,
        files: Arc<Vec<ChangedFile>>,
        load_ms: f64,
    ) {
        let key = CacheKey::List { commit, base };
        self.lists
            .insert(key.clone(), ListCacheEntry { files, load_ms });
        self.order.push_back(key);
        self.evict();
    }

    fn get_patch(&mut self, commit: Oid, file: Option<&str>) -> Option<(PatchContent, f64, f64)> {
        let key = CacheKey::Patch {
            commit,
            file: file.map(str::to_string),
        };
        let hit = self
            .patches
            .get(&key)
            .map(|e| (e.content.clone(), e.load_ms, e.parse_ms));
        if hit.is_some() {
            self.touch(&key);
        }
        hit
    }

    fn insert_patch(
        &mut self,
        commit: Oid,
        file: Option<&str>,
        content: PatchContent,
        load_ms: f64,
        parse_ms: f64,
    ) {
        // TooLarge 不缓存（大 diff 的降级决定每次重判，且没有可复用的解析产物）。
        let bytes = match &content {
            PatchContent::TooLarge { .. } => return,
            PatchContent::FullCommit { patch_bytes, .. }
            | PatchContent::SingleFile { patch_bytes, .. } => *patch_bytes,
        };
        let key = CacheKey::Patch {
            commit,
            file: file.map(str::to_string),
        };
        self.patch_bytes += bytes;
        self.patches.insert(
            key.clone(),
            PatchCacheEntry {
                content,
                load_ms,
                parse_ms,
                bytes,
            },
        );
        self.order.push_back(key);
        self.evict();
    }

    fn len(&self) -> usize {
        self.lists.len() + self.patches.len()
    }
}

// ---------------------------------------------------------------------------
// DiffBridge：每仓库标签一份（hub + 两条流水线的 DiffModel + 缓存）
// ---------------------------------------------------------------------------

/// 每仓库标签的 Diff 集成桥（issue #19）。`Arc` 共享；生命周期随
/// [`crate::commit_graph::SessionEntry`]（窗口关闭 → 注册表 detach → drop）。
pub struct DiffBridge {
    session: Arc<CommitGraphSession>,
    hub: SelectionHub,
    list: Arc<DiffModel<FileListPayload>>,
    patch: Arc<DiffModel<PatchPayload>>,
    cache: Arc<Mutex<DiffCache>>,
}

impl fmt::Debug for DiffBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiffBridge")
            .field("repo", &self.session.repo_path())
            .field("hub_generation", &self.hub.generation())
            .finish_non_exhaustive()
    }
}

impl DiffBridge {
    /// 以 Commit Graph 会话为底座创建（调度器与仓库路径复用会话）。
    pub fn new(session: Arc<CommitGraphSession>) -> Self {
        Self {
            session,
            hub: SelectionHub::default(),
            list: Arc::new(DiffModel::new()),
            patch: Arc::new(DiffModel::new()),
            cache: Arc::new(Mutex::new(DiffCache::new(
                DIFF_CACHE_MAX_ENTRIES,
                DIFF_CACHE_MAX_PATCH_BYTES,
            ))),
        }
    }

    pub fn repo_path(&self) -> &Path {
        self.session.repo_path()
    }

    pub fn hub(&self) -> &SelectionHub {
        &self.hub
    }

    pub fn list_model(&self) -> &Arc<DiffModel<FileListPayload>> {
        &self.list
    }

    pub fn patch_model(&self) -> &Arc<DiffModel<PatchPayload>> {
        &self.patch
    }

    fn scheduler(&self) -> &Scheduler {
        self.session.session().scheduler()
    }

    /// 请求一个 commit 的变更文件列表（numstat；缓存命中 → 同步投递，
    /// 返回 None；否则返回后台任务句柄，**drop 即取消**）。
    pub fn request_file_list(&self, commit: Oid, base: Option<Oid>) -> Option<TaskHandle<()>> {
        if let Some((files, load_ms)) = self
            .cache
            .lock()
            .expect("diff cache")
            .get_list(commit, base)
        {
            let epoch = self.list.request(DiffTarget::Commit(commit));
            self.list.complete(
                epoch.id,
                FileListPayload {
                    commit,
                    base,
                    files,
                    load_ms,
                    from_cache: true,
                },
            );
            return None;
        }
        let session = Arc::clone(&self.session);
        let model = Arc::clone(&self.list);
        let cache = Arc::clone(&self.cache);
        Some(spawn_diff_task(
            &model,
            self.scheduler(),
            DiffTarget::Commit(commit),
            move |token| {
                let t0 = Instant::now();
                let mut owned: Vec<String> = vec![
                    "-c".into(),
                    "core.autocrlf=false".into(),
                    "diff-tree".into(),
                    "-r".into(),
                    "--numstat".into(),
                    "-M".into(),
                    "-z".into(),
                    "--no-commit-id".into(),
                ];
                match base {
                    Some(b) => {
                        owned.push(b.to_string());
                        owned.push(commit.to_string());
                    }
                    None => {
                        owned.push("--root".into());
                        owned.push(commit.to_string());
                    }
                }
                let args: Vec<&str> = owned.iter().map(String::as_str).collect();
                let (out, truncated) =
                    run_git_bounded(session.repo_path(), &args, token, GIT_BUDGET, u64::MAX)
                        .map_err(git_error_string)?;
                if truncated {
                    return Err("numstat 输出异常截断".to_string());
                }
                let files = parse_numstat_z(&out)?;
                let payload = FileListPayload {
                    commit,
                    base,
                    files: Arc::new(files),
                    load_ms: ms_since(t0),
                    from_cache: false,
                };
                cache.lock().expect("diff cache").insert_list(
                    commit,
                    base,
                    Arc::clone(&payload.files),
                    payload.load_ms,
                );
                Ok(payload)
            },
        ))
    }

    /// 请求整个 commit 的 patch（急切路径；缓存命中 → 同步投递）。
    pub fn request_commit_patch(&self, commit: Oid, base: Option<Oid>) -> Option<TaskHandle<()>> {
        if let Some((content, load_ms, parse_ms)) = self
            .cache
            .lock()
            .expect("diff cache")
            .get_patch(commit, None)
        {
            let epoch = self.patch.request(DiffTarget::Commit(commit));
            self.patch.complete(
                epoch.id,
                PatchPayload {
                    target: DiffTarget::Commit(commit),
                    content,
                    load_ms,
                    parse_ms,
                    from_cache: true,
                },
            );
            return None;
        }
        let session = Arc::clone(&self.session);
        let model = Arc::clone(&self.patch);
        let cache = Arc::clone(&self.cache);
        Some(spawn_diff_task(
            &model,
            self.scheduler(),
            DiffTarget::Commit(commit),
            move |token| {
                let result = load_patch_payload(
                    session,
                    DiffTarget::Commit(commit),
                    commit,
                    base,
                    None,
                    token,
                );
                if let Ok(payload) = &result {
                    cache.lock().expect("diff cache").insert_patch(
                        commit,
                        None,
                        payload.content.clone(),
                        payload.load_ms,
                        payload.parse_ms,
                    );
                }
                result
            },
        ))
    }

    /// 请求 commit 内单个文件的 patch（惰性路径；缓存命中 → 同步投递）。
    pub fn request_file_patch(
        &self,
        commit: Oid,
        base: Option<Oid>,
        path: String,
    ) -> Option<TaskHandle<()>> {
        if let Some((content, load_ms, parse_ms)) = self
            .cache
            .lock()
            .expect("diff cache")
            .get_patch(commit, Some(&path))
        {
            let epoch = self.patch.request(DiffTarget::File {
                commit,
                path: path.clone(),
            });
            self.patch.complete(
                epoch.id,
                PatchPayload {
                    target: DiffTarget::File { commit, path },
                    content,
                    load_ms,
                    parse_ms,
                    from_cache: true,
                },
            );
            return None;
        }
        let session = Arc::clone(&self.session);
        let model = Arc::clone(&self.patch);
        let cache = Arc::clone(&self.cache);
        let target = DiffTarget::File {
            commit,
            path: path.clone(),
        };
        Some(spawn_diff_task(
            &model,
            self.scheduler(),
            target,
            move |token| {
                let file_target = DiffTarget::File {
                    commit,
                    path: path.clone(),
                };
                let result = load_patch_payload(
                    session,
                    file_target,
                    commit,
                    base,
                    Some(path.clone()),
                    token,
                );
                if let Ok(payload) = &result {
                    cache.lock().expect("diff cache").insert_patch(
                        commit,
                        Some(&path),
                        payload.content.clone(),
                        payload.load_ms,
                        payload.parse_ms,
                    );
                }
                result
            },
        ))
    }

    /// 缓存条目数（测试/观测用）。
    pub fn cache_len(&self) -> usize {
        self.cache.lock().expect("diff cache").len()
    }
}

/// 通用 diff 任务派生：`DiffModel::request`（epoch 令牌）→ 会话调度器
/// Interactive 任务 → `complete` / `fail`（仅 epoch 仍当前时投递）。
/// 返回的任务句柄 drop 即取消。
fn spawn_diff_task<D: Send + Sync + 'static>(
    model: &Arc<DiffModel<D>>,
    scheduler: &Scheduler,
    target: DiffTarget,
    load: impl FnOnce(&CancelToken) -> Result<D, String> + Send + 'static,
) -> TaskHandle<()> {
    let epoch = model.request(target);
    let model2 = Arc::clone(model);
    let epoch_id = epoch.id;
    let epoch_token = epoch.token;
    scheduler.spawn(Priority::Interactive, move |task_token| {
        if task_token.is_cancelled() || epoch_token.is_cancelled() {
            return;
        }
        match load(&epoch_token) {
            Ok(payload) => {
                model2.complete(epoch_id, payload);
            }
            Err(message) => {
                model2.fail(epoch_id, message);
            }
        }
    })
}

/// 拉取并解析 patch（全 commit 或单文件；后台任务线程执行）。
///
/// 渐进有界读：读满 [`DIFF_DEGRADE_MAX_BYTES`] 即 kill 子进程并返回
/// [`PatchContent::TooLarge`]——不阻塞、不无界吃内存。
#[allow(clippy::too_many_arguments)]
fn load_patch_payload(
    session: Arc<CommitGraphSession>,
    target: DiffTarget,
    commit: Oid,
    base: Option<Oid>,
    path: Option<String>,
    token: &CancelToken,
) -> Result<PatchPayload, String> {
    let t0 = Instant::now();
    let mut owned: Vec<String> = vec![
        "-c".into(),
        "core.autocrlf=false".into(),
        "diff-tree".into(),
        "-p".into(),
        "-M".into(),
        "-U3".into(),
        "--no-commit-id".into(),
    ];
    match base {
        Some(b) => {
            owned.push(b.to_string());
            owned.push(commit.to_string());
        }
        None => {
            owned.push("--root".into());
            owned.push(commit.to_string());
        }
    }
    if path.is_some() {
        owned.push("--".into());
        owned.push(path.clone().expect("path checked"));
    }
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let (out, truncated) = run_git_bounded(
        session.repo_path(),
        &args,
        token,
        GIT_BUDGET,
        DIFF_DEGRADE_MAX_BYTES,
    )
    .map_err(git_error_string)?;
    let load_ms = ms_since(t0);
    if truncated {
        return Ok(PatchPayload {
            target,
            content: PatchContent::TooLarge {
                bytes_read: out.len() as u64,
            },
            load_ms,
            parse_ms: 0.0,
            from_cache: false,
        });
    }
    let t1 = Instant::now();
    let text = String::from_utf8_lossy(&out).into_owned();
    let patch_bytes = out.len() as u64;
    drop(out);
    // 双解析：diff-core 出统计/降级判定；GPUI Kit 出渲染结构。
    let core_files =
        diff_core::parse_patch(&text).map_err(|e| format!("diff-core 解析 patch 失败：{e}"))?;
    let analysis = analyze_core_patch(&core_files);
    let gpui_files =
        DiffFile::parse(&text).map_err(|e| format!("GPUI Kit 解析 patch 失败：{e}"))?;
    let parse_ms = ms_since(t1);
    let content = match path {
        Some(path) => PatchContent::SingleFile {
            path,
            files: Arc::new(gpui_files),
            meta: Arc::new(analysis.metas),
            patch_bytes,
            plain_lines: analysis.plain_lines,
        },
        None => PatchContent::FullCommit {
            files: Arc::new(gpui_files),
            meta: Arc::new(analysis.metas),
            patch_bytes,
            plain_lines: analysis.plain_lines,
        },
    };
    Ok(PatchPayload {
        target,
        content,
        load_ms,
        parse_ms,
        from_cache: false,
    })
}

// ---------------------------------------------------------------------------
// AppDiff：GPUI Kit Diff 组件的自有封装壳（R1 隔离）
// ---------------------------------------------------------------------------

/// GPUI Kit `Diff` 组件的封装壳。ui-workbench 内只有本结构持有
/// `gpui_kit::component::diff` 的类型（R1 隔离；后续换实现只改这里）。
pub struct AppDiff {
    state: Entity<DiffState>,
    mode: DiffMode,
    plain_lines: bool,
}

/// GPUI Kit `DiffState` 的默认语法高亮行长上限（组件出厂值，镜像）。
const DEFAULT_SYNTAX_MAX_LINE_LEN: usize = 1000;

impl AppDiff {
    /// 空壳（无文件）。
    pub fn new<T: 'static>(_window: &mut Window, cx: &mut Context<T>) -> Self {
        let state =
            cx.new(|cx| DiffState::new(Vec::<DiffFile>::new(), cx).with_mode(DiffMode::Split));
        Self {
            state,
            mode: DiffMode::Split,
            plain_lines: false,
        }
    }

    pub fn entity(&self) -> &Entity<DiffState> {
        &self.state
    }

    pub fn mode(&self) -> DiffMode {
        self.mode
    }

    /// 当前模式名（`Split` / `Unified`；PR 面板按钮文案用）。
    pub fn mode_label(&self) -> &'static str {
        match self.mode {
            DiffMode::Split => "Split",
            _ => "Unified",
        }
    }

    pub fn plain_lines(&self) -> bool {
        self.plain_lines
    }

    /// 装载解析产物（替换文件并重置展开/滚动；issue #19：默认上下文 3 行
    /// 折叠为组件默认）。`plain_lines` 时降级为纯行 diff（关词级内联 +
    /// 语法高亮）。
    pub fn set_files<T: 'static>(
        &mut self,
        files: Vec<DiffFile>,
        plain_lines: bool,
        cx: &mut Context<T>,
    ) {
        self.plain_lines = plain_lines;
        self.state.update(cx, |state, cx| {
            if plain_lines {
                state.set_inline_unit(None, cx);
                state.set_syntax_max_line_length(0, cx);
            } else {
                state.set_inline_unit(Some(DiffInlineUnit::Word), cx);
                state.set_syntax_max_line_length(DEFAULT_SYNTAX_MAX_LINE_LEN, cx);
            }
            state.set_files(files, cx);
        });
    }

    /// 装载后台解析好的 [`ParsedPatch`]（PR diff 复用入口）。
    pub fn set_parsed<T: 'static>(&mut self, parsed: &ParsedPatch, cx: &mut Context<T>) {
        self.set_files((*parsed.files).clone(), parsed.plain_lines, cx);
    }

    /// 清空为无文件状态（切换选中 PR 时）。
    pub fn clear<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.set_files(Vec::new(), false, cx);
    }

    /// Split/Unified 切换（返回切换后的模式）。
    pub fn toggle_mode<T: 'static>(&mut self, cx: &mut Context<T>) -> DiffMode {
        self.mode = match self.mode {
            DiffMode::Split => DiffMode::Unified,
            _ => DiffMode::Split,
        };
        let mode = self.mode;
        self.state.update(cx, |state, cx| state.set_mode(mode, cx));
        mode
    }

    /// 展开全部未变上下文。
    pub fn expand_all<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.state
            .update(cx, |state, cx| state.expand_unchanged(cx));
    }

    /// 折叠未变上下文（回到默认 3 行上下文）。
    pub fn collapse_all<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.state
            .update(cx, |state, cx| state.collapse_unchanged(cx));
    }

    /// 跳到下一处变更。
    pub fn next_change<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.state.update(cx, |state, cx| state.next_change(cx));
    }

    /// 跳到上一处变更。
    pub fn previous_change<T: 'static>(&mut self, cx: &mut Context<T>) {
        self.state.update(cx, |state, cx| state.previous_change(cx));
    }

    /// 滚动到指定文件的头部（文件列表 ↔ Diff 联动）。
    pub fn scroll_to_file<T: 'static>(&mut self, path: &str, cx: &mut Context<T>) {
        self.state
            .update(cx, |state, cx| state.scroll_to_file(path, cx));
    }

    /// 滚动到指定行（bench 脚本化滚动用）。
    pub fn scroll_to_line<T: 'static>(&mut self, path: &str, line: usize, cx: &mut Context<T>) {
        let position = DiffLinePosition::new(path, DiffSide::Modified, line);
        self.state
            .update(cx, |state, cx| state.scroll_to_line(position, cx));
    }

    /// 渲染（GPUI Kit `Diff` 元素）。
    pub fn render(&self) -> Diff {
        Diff::new(&self.state)
    }
}

// ---------------------------------------------------------------------------
// DiffPanelView：底 dock Diff 面板的视图
// ---------------------------------------------------------------------------

/// 文件列表侧的 UI 状态。
#[derive(Debug, Clone)]
enum FilesView {
    /// 未选中 commit。
    Idle,
    /// numstat 加载中。
    Loading,
    /// 就绪。
    Ready(Arc<Vec<ChangedFile>>),
    /// 加载失败。
    Error(String),
}

/// Diff 区域的 UI 状态。
#[derive(Debug, Clone)]
pub enum PatchView {
    /// 未选中 commit。
    Idle,
    /// 后台加载/解析中（首屏骨架）。
    Loading,
    /// 全 commit patch 就绪（急切路径）。
    FullReady { plain_lines: bool },
    /// 单文件 patch 就绪（惰性路径）。
    SingleReady { plain_lines: bool },
    /// patch 过大 → 已降级（惰性模式：点选文件按需加载）。
    TooLarge { bytes_read: u64 },
    /// 二进制文件提示。
    Binary { path: String },
    /// 加载失败。
    Error(String),
}

/// 文件列表与 Diff 面板共享的可变状态（DiffFileRows 委托共读）。
#[derive(Default)]
struct FilesShared {
    files: Arc<Vec<ChangedFile>>,
    selected: Option<usize>,
}

/// 文件列表虚拟行数据源（虚拟化纪律 §8 R3：文件数可超 100）。
struct DiffFileRows {
    shared: Arc<Mutex<FilesShared>>,
    panel: WeakEntity<DiffPanelView>,
    /// 所属 DockArea（行内「Blame」/「文件历史」入口打开对应底 dock 面板）。
    area: Option<WeakEntity<DockArea>>,
}

impl RowProvider for DiffFileRows {
    fn rows(&self, _cx: &App) -> usize {
        self.shared.lock().expect("files shared mutex").files.len()
    }

    fn selected_row(&self) -> Option<usize> {
        self.shared.lock().expect("files shared mutex").selected
    }

    fn on_selected(&mut self, row: Option<usize>) {
        self.shared.lock().expect("files shared mutex").selected = row;
    }

    fn on_selected_ctx(
        &mut self,
        row: Option<usize>,
        _window: &mut Window,
        cx: &mut Context<ListState<VirtualListDelegate<Self>>>,
    ) {
        self.shared.lock().expect("files shared mutex").selected = row;
        self.panel
            .update(cx, |panel, cx| panel.on_file_row_selected(row, cx))
            .ok();
    }

    fn render_row(&mut self, row: usize, cx: &App) -> AnyElement {
        let shared = self.shared.lock().expect("files shared mutex");
        let Some(file) = shared.files.get(row) else {
            return div().h(px(FILE_ROW_HEIGHT)).w_full().into_any_element();
        };
        let selected = shared.selected == Some(row);
        let path = SharedString::from(file.path.clone());
        let file_path_for_actions = file.path.clone();
        let rename = file
            .old_path
            .as_ref()
            .map(|old| SharedString::from(format!("{old} → {}", file.path)));
        let counts = if file.binary {
            SharedString::from("binary")
        } else {
            SharedString::from(format!(
                "+{} -{}",
                file.added.unwrap_or(0),
                file.deleted.unwrap_or(0)
            ))
        };
        let counts_color: gpui_kit::Hsla;
        let badge: Option<&'static str>;
        let badge_color: gpui_kit::Hsla;
        if file.binary {
            counts_color = cx.theme().muted_foreground;
            badge = Some("B");
            badge_color = rgb(0x9a6ee8).into();
        } else if file.old_path.is_some() {
            counts_color = rgb(0xe5b445).into();
            badge = Some("R");
            badge_color = rgb(0xe5b445).into();
        } else {
            counts_color = rgb(0x2fbf71).into();
            badge = None;
            badge_color = rgb(0x2fbf71).into();
        }
        drop(shared);
        let muted = cx.theme().muted_foreground;

        let mut line = h_flex()
            .h(px(FILE_ROW_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_2()
            .text_size(px(12.0))
            .when(selected, |el| el.bg(rgb(0x24304a)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(cx.theme().foreground)
                    .child(rename.unwrap_or(path)),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.0))
                    .text_color(counts_color)
                    .child(counts),
            );
        if let Some(badge) = badge {
            line = line.child(
                div()
                    .flex_none()
                    .w(px(14.0))
                    .text_size(px(11.0))
                    .text_color(badge_color)
                    .child(badge),
            );
        }
        let area_blame = self.area.clone();
        let path_blame = file_path_for_actions.clone();
        line = line.child(
            div()
                .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                    "diff-file-{row}-blame"
                ))))
                .test_support()
                .aria_label(format!("Blame {}", path_blame))
                .flex_none()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .text_size(px(10.0))
                .text_color(muted)
                .hover(|el| el.bg(rgb(0x1f2937)))
                .on_click(move |_event, window, cx: &mut App| {
                    cx.stop_propagation();
                    if let Some(area) = area_blame.clone() {
                        crate::panels::open_blame_panel_for_area(
                            area,
                            path_blame.clone(),
                            None,
                            window,
                            cx,
                        );
                    }
                })
                .child("Blame"),
        );
        let area_history = self.area.clone();
        let path_history = file_path_for_actions;
        line = line.child(
            div()
                .id(gpui_kit::ElementId::Name(SharedString::from(format!(
                    "diff-file-{row}-history"
                ))))
                .test_support()
                .aria_label(format!("文件历史 {}", path_history))
                .flex_none()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .text_size(px(10.0))
                .text_color(muted)
                .hover(|el| el.bg(rgb(0x1f2937)))
                .on_click(move |_event, window, cx: &mut App| {
                    cx.stop_propagation();
                    if let Some(area) = area_history.clone() {
                        crate::panels::open_file_history_panel_for_area(
                            area,
                            path_history.clone(),
                            window,
                            cx,
                        );
                    }
                })
                .child("历史"),
        );
        line.into_any_element()
    }
}

/// Diff 面板视图（issue #19）。生命周期与面板一致；会话与桥经
/// [`crate::commit_graph::SessionEntry`] 注入（`DiffPanel::for_area`）。
pub struct DiffPanelView {
    session: Arc<CommitGraphSession>,
    bridge: Arc<DiffBridge>,
    /// 自身弱引用（按钮回调从任意 cx 唤回面板；render 的 cx 是外层面板的）。
    weak: WeakEntity<DiffPanelView>,
    app_diff: AppDiff,
    file_list: Entity<ListState<VirtualListDelegate<DiffFileRows>>>,
    files_shared: Arc<Mutex<FilesShared>>,
    /// 当前选中的 commit（hub 最近一条）。
    current: Option<CommitSelection>,
    files: FilesView,
    patch: PatchView,
    /// 大 commit 惰性模式（TooLarge 后置 true；单文件按需加载）。
    lazy_mode: bool,
    /// 当前选中文件（文件列表行号）。
    selected_file: Option<usize>,
    /// 选中 commit 后需定位的文件路径（文件历史联动；apply_list 时消费）。
    pending_file: Option<String>,
    /// 最近一次选区描述（Diff 组件 SelectionEnded 事件透出）。
    selection_text: Option<SharedString>,
    /// 本地签名验证结果（issue #105；`signing::verify_commit`）。
    signature: Option<signing::SignatureInfo>,
    signature_loading: bool,
    signature_error: Option<String>,
    /// GitHub commit verification 状态（只来自 API；绝不伪造 Verified）。
    github_verification: crate::signing_ui::GitHubVerificationState,
    github_remote: Option<String>,
    /// 验证任务代数（切换 commit 时丢弃旧结果）。
    verification_generation: u64,
    status: SharedString,
    /// hub 已消费的代数（泵去重）。
    hub_seen: u64,
    list_rev_seen: u64,
    patch_rev_seen: u64,
    /// 在跑任务句柄：**替换或 drop 即取消**（issue #19 取消语义）。
    list_task: Option<TaskHandle<()>>,
    patch_task: Option<TaskHandle<()>>,
    /// GPUI 订阅（Diff 组件事件）。
    _diff_subscription: Subscription,
    /// GPUI 观察（DiffState notify → 强制窗口重绘）。
    _diff_observe: Subscription,
    /// bench 状态（`--diff-bench` 时安装）。
    bench: Option<DiffBenchState>,
}

impl DiffPanelView {
    /// 构建视图（由 `DiffPanel::with_entry` 调用）。
    pub fn new(
        session: Arc<CommitGraphSession>,
        bridge: Arc<DiffBridge>,
        window: &mut Window,
        cx: &mut Context<DiffPanelView>,
    ) -> Self {
        Self::new_with_area(session, bridge, None, window, cx)
    }

    /// 带所属 DockArea 构建（文件列表行内「Blame」/「文件历史」入口用）。
    pub(crate) fn new_with_area(
        session: Arc<CommitGraphSession>,
        bridge: Arc<DiffBridge>,
        area: Option<WeakEntity<DockArea>>,
        window: &mut Window,
        cx: &mut Context<DiffPanelView>,
    ) -> Self {
        let weak = cx.weak_entity();
        let app_diff = AppDiff::new(window, cx);
        let diff_subscription = cx.subscribe_in(
            app_diff.entity(),
            window,
            |this, _state, event: &DiffEvent, _window, cx| {
                match event {
                    DiffEvent::Scrolled => {
                        if let Some(bench) = this.bench.as_mut() {
                            bench.record_scroll_event();
                        }
                    }
                    DiffEvent::SelectionEnded(range) => {
                        this.selection_text = Some(SharedString::from(format!(
                            "选区：{} 第 {}..={} 行（{}）",
                            range.path(),
                            range.start(),
                            range.end(),
                            match range.side() {
                                DiffSide::Original => "旧侧",
                                DiffSide::Modified => "新侧",
                            },
                        )));
                    }
                    _ => {}
                }
                // 事件改了状态文本；通知面板重绘。
                cx.notify();
            },
        );
        let files_shared: Arc<Mutex<FilesShared>> = Arc::new(Mutex::new(FilesShared::default()));
        // DiffState 的后台 presentation（语法高亮准备）完成只发实体 notify；
        // 无输入事件时窗口不会因实体 notify 自动呈现新帧（真机实测 diff 区
        // 会停在空白），这里观察并强制重绘。
        let diff_observe =
            cx.observe_in(app_diff.entity(), window, |_this, _entity, window, cx| {
                window.refresh();
                cx.notify();
            });
        let file_list = virtual_list_state(
            DiffFileRows {
                shared: Arc::clone(&files_shared),
                panel: cx.weak_entity(),
                area,
            },
            window,
            cx,
        );
        let mut view = Self {
            session,
            bridge,
            weak,
            app_diff,
            file_list,
            files_shared,
            current: None,
            files: FilesView::Idle,
            patch: PatchView::Idle,
            lazy_mode: false,
            selected_file: None,
            pending_file: None,
            selection_text: None,
            signature: None,
            signature_loading: false,
            signature_error: None,
            github_verification: crate::signing_ui::GitHubVerificationState::NotChecked,
            github_remote: None,
            verification_generation: 0,
            status: SharedString::from("在 Commit Graph 里点选一个 commit 查看只读 Diff"),
            hub_seen: 0,
            list_rev_seen: 0,
            patch_rev_seen: 0,
            list_task: None,
            patch_task: None,
            _diff_subscription: diff_subscription,
            _diff_observe: diff_observe,
            bench: None,
        };
        if cx.has_global::<DiffBenchRun>() {
            view.bench = Some(DiffBenchState::new());
            let weak = cx.weak_entity();
            window.on_next_frame(move |window, cx| diff_bench_tick(weak, window, cx));
        }
        spawn_pump(window, cx);
        view
    }

    pub fn session(&self) -> &Arc<CommitGraphSession> {
        &self.session
    }

    pub fn bridge(&self) -> &Arc<DiffBridge> {
        &self.bridge
    }

    pub fn app_diff(&self) -> &AppDiff {
        &self.app_diff
    }

    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn current(&self) -> Option<&CommitSelection> {
        self.current.as_ref()
    }

    pub fn files(&self) -> Option<&Arc<Vec<ChangedFile>>> {
        match &self.files {
            FilesView::Ready(files) => Some(files),
            _ => None,
        }
    }

    pub fn patch_state(&self) -> &PatchView {
        &self.patch
    }

    /// 当前选中的文件列表行号（测试断言文件历史 → Diff 定位用）。
    pub fn selected_file(&self) -> Option<usize> {
        self.selected_file
    }

    /// 当前选中 commit 的本地签名验证结果（issue #105）。
    pub fn signature(&self) -> Option<&signing::SignatureInfo> {
        self.signature.as_ref()
    }

    pub fn signature_loading(&self) -> bool {
        self.signature_loading
    }

    pub fn signature_error(&self) -> Option<&str> {
        self.signature_error.as_deref()
    }

    /// 当前选中 commit 的 GitHub 验证状态（只来自 API 返回）。
    pub fn github_verification(&self) -> &crate::signing_ui::GitHubVerificationState {
        &self.github_verification
    }

    pub fn github_remote(&self) -> Option<&str> {
        self.github_remote.as_deref()
    }

    /// 选中一个 commit（hub 泵、bench 与测试共用入口）：
    /// 发起文件列表 + 全 commit patch 两条流水线（缓存命中同步完成）。
    pub fn select_commit(&mut self, sel: CommitSelection, cx: &mut Context<Self>) {
        self.select_commit_with_file(sel, None, cx);
    }

    /// 选中一个 commit 并定位到指定文件（文件历史条目点击联动入口）。
    pub fn select_commit_with_file(
        &mut self,
        sel: CommitSelection,
        file: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let oid = sel.oid;
        let base = sel.base;
        self.current = Some(sel);
        self.selected_file = None;
        self.pending_file = file;
        self.lazy_mode = false;
        self.selection_text = None;
        // 签名验证重置并后台执行（本地 verify-commit + 可选 GitHub API）。
        self.verification_generation = self.verification_generation.wrapping_add(1);
        let generation = self.verification_generation;
        self.signature = None;
        self.signature_loading = true;
        self.signature_error = None;
        self.github_verification = crate::signing_ui::GitHubVerificationState::Loading;
        self.github_remote = None;
        let repo_path = self.session.repo_path().to_path_buf();
        let oid_hex = oid.to_string();
        let configured_host = if cx.has_global::<crate::preferences::SettingsGlobal>() {
            cx.global::<crate::preferences::SettingsGlobal>()
                .store
                .resolve()
                .accounts
                .github_host
        } else {
            "github.com".to_string()
        };
        let overrides = crate::signing_ui::test_overrides(cx).cloned();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    crate::signing_ui::verify_commit_details_blocking(
                        &repo_path,
                        &oid_hex,
                        &configured_host,
                        overrides.as_ref(),
                    )
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.verification_generation != generation {
                    return;
                }
                view.signature_loading = false;
                match outcome.local {
                    Ok(info) => {
                        view.signature = Some(info);
                        view.signature_error = None;
                    }
                    Err(err) => {
                        view.signature = None;
                        view.signature_error = Some(err);
                    }
                }
                view.github_verification = outcome.github;
                view.github_remote = outcome.github_remote;
                cx.notify();
            });
        })
        .detach();
        self.files = FilesView::Loading;
        self.patch = PatchView::Loading;
        {
            let mut shared = self.files_shared.lock().expect("files shared mutex");
            shared.files = Arc::new(Vec::new());
            shared.selected = None;
        }
        // 两条流水线（各自 LatestSlot：新请求即取消旧任务并丢弃旧结果）。
        self.list_task = self.bridge.request_file_list(oid, base);
        self.patch_task = self.bridge.request_commit_patch(oid, base);
        // 缓存命中路径：模型已同步 Ready → 同帧生效（≤16ms 预算）。
        self.apply_models_if_ready(cx);
        self.refresh_status();
        cx.notify();
    }

    /// 手动刷新一次（泵、测试共用）：hub → select；模型 → UI。
    /// 返回本次是否有任何状态变化（供泵决定是否 `window.refresh()` 强制
    /// 重绘——无输入事件时 GPUI 不会因实体 notify 自动呈现新帧，实测
    /// 后台任务完成后画面会停在骨架屏，见 issue #19 真机截图记录）。
    pub fn poll_once(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        if let Some((sel, file)) = self.bridge.hub.take_if_newer_with_file(&mut self.hub_seen) {
            self.select_commit_with_file(sel, file, cx);
            changed = true;
        }
        changed = self.apply_models_if_ready(cx) || changed;
        changed
    }

    /// 应用两条流水线已就绪的最新载荷（revision 变化才动手）。
    fn apply_models_if_ready(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        // 文件列表模型。
        match self.bridge.list_model().snapshot() {
            VmDiffState::Ready(snap) if snap.revision() != self.list_rev_seen => {
                self.list_rev_seen = snap.revision();
                let payload = snap.payload().as_ref().clone();
                self.apply_list(payload, cx);
                changed = true;
            }
            VmDiffState::Error {
                revision, message, ..
            } if revision != self.list_rev_seen => {
                self.list_rev_seen = revision;
                self.files = FilesView::Error(message.to_string());
                self.set_status(format!("文件列表加载失败：{message}"));
                changed = true;
            }
            _ => {}
        }
        // patch 模型。
        match self.bridge.patch_model().snapshot() {
            VmDiffState::Ready(snap) if snap.revision() != self.patch_rev_seen => {
                self.patch_rev_seen = snap.revision();
                let payload = snap.payload().as_ref().clone();
                self.apply_patch(payload, cx);
                changed = true;
            }
            VmDiffState::Error {
                revision, message, ..
            } if revision != self.patch_rev_seen => {
                self.patch_rev_seen = revision;
                self.patch = PatchView::Error(message.to_string());
                self.set_status(format!("Diff 加载失败：{message}"));
                changed = true;
            }
            _ => {}
        }
        if let Some(bench) = self.bench.as_mut() {
            bench.observe_models(&self.patch, &self.session, self.current.as_ref());
        }
        changed
    }

    fn apply_list(&mut self, payload: FileListPayload, cx: &mut Context<Self>) {
        let files = payload.files.clone();
        let pending_file = self.pending_file.take();
        self.files = FilesView::Ready(Arc::clone(&files));
        let selected = pending_file
            .as_ref()
            .and_then(|wanted| {
                files.iter().position(|file| {
                    file.path == *wanted || file.old_path.as_deref() == Some(wanted.as_str())
                })
            })
            .or_else(|| (!files.is_empty()).then_some(0));
        {
            let mut shared = self.files_shared.lock().expect("files shared mutex");
            shared.files = Arc::clone(&files);
            shared.selected = selected;
        }
        self.selected_file = selected;
        let totals = totals_of(&files);
        self.set_status(format!(
            "commit {} · {} 个文件 · +{} -{}{}（列表 {:.1}ms{}）",
            self.current
                .as_ref()
                .map(|c| c.oid.hex_prefix(7))
                .unwrap_or_default(),
            files.len(),
            totals.0,
            totals.1,
            if payload.from_cache { "，缓存" } else { "" },
            payload.load_ms,
            if payload.from_cache { "/同步" } else { "" },
        ));
        // 文件列表实体内容变化：显式通知（独立实体渲染缓存纪律）。
        self.file_list.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn apply_patch(&mut self, payload: PatchPayload, cx: &mut Context<Self>) {
        match payload.content {
            PatchContent::FullCommit {
                files,
                meta,
                plain_lines,
                ..
            } => {
                self.lazy_mode = false;
                self.patch = PatchView::FullReady { plain_lines };
                self.app_diff.set_files((*files).clone(), plain_lines, cx);
                let hunks = meta.iter().map(|m| m.hunks).sum::<usize>();
                self.set_status(format!(
                    "全量 patch 就绪{}：{} 文件 {hunks} hunk · load {:.1}ms · parse {:.1}ms{}",
                    if payload.from_cache {
                        "（缓存）"
                    } else {
                        ""
                    },
                    meta.len(),
                    payload.load_ms,
                    payload.parse_ms,
                    if plain_lines {
                        " · 纯行 diff（超长行）"
                    } else {
                        ""
                    },
                ));
                // 与文件列表联动：选中文件滚到对应文件头。
                if let Some(ix) = self.selected_file
                    && let Some(file) = self
                        .files_shared
                        .lock()
                        .expect("files shared mutex")
                        .files
                        .get(ix)
                {
                    let path = file.path.clone();
                    self.app_diff.scroll_to_file(&path, cx);
                }
            }
            PatchContent::SingleFile {
                path,
                files,
                meta,
                plain_lines,
                ..
            } => {
                self.patch = PatchView::SingleReady { plain_lines };
                self.app_diff.set_files((*files).clone(), plain_lines, cx);
                let binary = meta.first().map(|m| m.is_binary).unwrap_or(false);
                self.set_status(format!(
                    "单文件 {} · {} hunk{} · load {:.1}ms · parse {:.1}ms{}{}",
                    path,
                    meta.first().map(|m| m.hunks).unwrap_or(0),
                    if binary { " · binary" } else { "" },
                    payload.load_ms,
                    payload.parse_ms,
                    if payload.from_cache { " · 缓存" } else { "" },
                    if plain_lines {
                        " · 纯行 diff（超长行）"
                    } else {
                        ""
                    },
                ));
            }
            PatchContent::TooLarge { bytes_read } => {
                self.lazy_mode = true;
                self.patch = PatchView::TooLarge { bytes_read };
                self.set_status(format!(
                    "diff 超过 {} MiB（读到 {} MiB）→ 已降级：文件列表照常，点选文件按需加载单文件 diff",
                    DIFF_DEGRADE_MAX_BYTES / (1024 * 1024),
                    bytes_read / (1024 * 1024),
                ));
                // 惰性路径：自动加载第一个非二进制文件。
                let first = {
                    let shared = self.files_shared.lock().expect("files shared mutex");
                    self.selected_file
                        .filter(|&ix| shared.files.get(ix).is_some_and(|f| !f.binary))
                        .or_else(|| shared.files.iter().position(|f| !f.binary))
                };
                if let Some(ix) = first {
                    self.selected_file = Some(ix);
                    let file =
                        self.files_shared.lock().expect("files shared mutex").files[ix].clone();
                    self.request_single_file(file, cx);
                }
            }
        }
        cx.notify();
    }

    /// 文件列表行被点选（虚拟列表 on_selected_ctx 回调）。
    pub(crate) fn on_file_row_selected(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.selected_file = row;
        let Some(row) = row else {
            return;
        };
        let file = {
            let shared = self.files_shared.lock().expect("files shared mutex");
            shared.files.get(row).cloned()
        };
        let Some(file) = file else {
            return;
        };
        if file.binary {
            // 二进制：不发子进程，直接提示卡。
            self.patch_task = None; // 丢弃在跑的单文件任务（drop 即取消）
            self.patch = PatchView::Binary {
                path: file.path.clone(),
            };
            self.set_status(format!("{} 是二进制文件，无文本 diff", file.path));
            cx.notify();
            return;
        }
        if self.lazy_mode {
            self.request_single_file(file, cx);
        } else if let PatchView::FullReady { .. } = self.patch {
            // 急切路径：全量已在渲染，滚动联动即可。
            let path = file.path.clone();
            self.app_diff.scroll_to_file(&path, cx);
            self.set_status(format!(
                "已定位文件 {path}（全量 patch 急切路径，无需再拉取）"
            ));
            cx.notify();
        }
    }

    fn request_single_file(&mut self, file: ChangedFile, cx: &mut Context<Self>) {
        let Some(sel) = self.current.clone() else {
            return;
        };
        self.patch = PatchView::Loading;
        self.patch_task = self.bridge.request_file_patch(sel.oid, sel.base, file.path);
        self.apply_models_if_ready(cx);
        cx.notify();
    }

    fn set_status(&mut self, text: impl Into<SharedString>) {
        self.status = text.into();
    }

    fn refresh_status(&mut self) {
        if let Some(sel) = &self.current {
            self.set_status(format!(
                "commit {} {} — 正在加载文件列表与 diff…",
                sel.oid.hex_prefix(7),
                sel.subject
            ));
        }
    }

    /// Split/Unified 切换（按钮入口）。
    pub fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        let mode = self.app_diff.toggle_mode(cx);
        self.set_status(format!("已切换到 {mode:?} 视图"));
        cx.notify();
    }

    /// 渲染面板内容：头栏（commit 信息 + 按钮）+ 文件列表 | Diff + 状态栏。
    /// 由 `DiffPanel::Render` 在本实体 update 闭包内调用（DiffPanelView
    /// 是真正的 GPUI 实体：泵/订阅/按钮都需要实体上下文）。
    pub fn render(&mut self, cx: &mut Context<Self>) -> gpui_kit::Div {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let weak = self.weak.clone();

        let mode = self.app_diff.mode();
        let mut header = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .text_size(px(11.0))
            .text_color(muted)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(SharedString::from(self.header_text())),
            )
            .child(
                Button::new("diff-mode-toggle")
                    .label(match mode {
                        DiffMode::Split => "切到 Unified",
                        _ => "切到 Split",
                    })
                    .on_click({
                        let weak = weak.clone();
                        move |_, _window, cx| {
                            weak.update(cx, |view, cx| view.toggle_mode(cx)).ok();
                        }
                    }),
            )
            .child(Button::new("diff-expand").label("展开").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |view, cx| {
                        view.app_diff.expand_all(cx);
                        view.set_status("已展开全部上下文");
                        cx.notify();
                    })
                    .ok();
                }
            }))
            .child(Button::new("diff-collapse").label("折叠").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |view, cx| {
                        view.app_diff.collapse_all(cx);
                        view.set_status("已折叠上下文（默认 3 行）");
                        cx.notify();
                    })
                    .ok();
                }
            }))
            .child(Button::new("diff-prev-change").label("↑ 变更").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |view, cx| view.app_diff.previous_change(cx))
                        .ok();
                }
            }))
            .child(Button::new("diff-next-change").label("↓ 变更").on_click({
                let weak = weak.clone();
                move |_, _window, cx| {
                    weak.update(cx, |view, cx| view.app_diff.next_change(cx))
                        .ok();
                }
            }));

        if let Some(bench) = self.bench.as_ref()
            && let Some(text) = bench.phase_label()
        {
            header = header.child(
                div()
                    .flex_none()
                    .text_color(rgb(0xe5b445))
                    .child(SharedString::from(text)),
            );
        }

        // 签名徽标 strip（issue #105）：本地 git 验证 + GitHub verification API。
        let signature_strip: Option<AnyElement> = self.current.as_ref().map(|_| {
            let local_label = if self.signature_loading {
                "本地验证中…".to_string()
            } else if self.signature_error.is_some() {
                "本地验证失败".to_string()
            } else if let Some(info) = &self.signature {
                crate::signing_ui::local_signature_badge_label(info.status).to_string()
            } else {
                "Unknown".to_string()
            };
            let local_color = if self.signature_loading {
                0x8b949e
            } else if self.signature_error.is_some() {
                0xef6e5e
            } else if let Some(info) = &self.signature {
                crate::signing_ui::local_signature_badge_color(info.status)
            } else {
                0xe5b445
            };
            let local_detail = if self.signature_loading {
                "本地验证：正在运行 git verify-commit / %G?…".to_string()
            } else if let Some(error) = &self.signature_error {
                format!("本地验证失败：{error}")
            } else if let Some(info) = &self.signature {
                crate::signing_ui::describe_signature_info(info)
            } else {
                "本地验证：无结果".to_string()
            };
            let github_badge = self.github_verification.badge();
            let github_detail = self.github_verification.detail_text();
            let detail_text = match &self.github_remote {
                Some(remote) if !github_detail.contains(remote) => {
                    format!("{local_detail} · {github_detail} · GitHub 远端 {remote}")
                }
                _ => format!("{local_detail} · {github_detail}"),
            };
            let mut badges = h_flex().gap_2().items_center().child(
                div()
                    .id(gpui_kit::ElementId::Name(SharedString::from(
                        "commit-signature-badge",
                    )))
                    .test_support()
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(rgb(local_color).opacity(0.2))
                    .text_color(rgb(local_color))
                    .text_size(px(10.0))
                    .aria_label(format!("{local_label} · {local_detail}"))
                    .child(SharedString::from(local_label)),
            );
            if let Some((label, color)) = github_badge {
                badges = badges.child(
                    div()
                        .id(gpui_kit::ElementId::Name(SharedString::from(
                            "commit-github-verified-badge",
                        )))
                        .test_support()
                        .flex_none()
                        .px_1()
                        .rounded_sm()
                        .bg(rgb(color).opacity(0.2))
                        .text_color(rgb(color))
                        .text_size(px(10.0))
                        .aria_label(format!("{label} · {github_detail}"))
                        .child(SharedString::from(label)),
                );
            }
            v_flex()
                .id(gpui_kit::ElementId::Name(SharedString::from(
                    "commit-signature-strip",
                )))
                .test_support()
                .w_full()
                .flex_none()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(border)
                .child(badges)
                .child(
                    div()
                        .id(gpui_kit::ElementId::Name(SharedString::from(
                            "commit-signature-detail",
                        )))
                        .test_support()
                        .w_full()
                        .text_size(px(10.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .aria_label(detail_text.clone())
                        .child(SharedString::from(detail_text)),
                )
                .into_any_element()
        });

        v_flex()
            .size_full()
            .text_color(cx.theme().foreground)
            .child(header)
            .when_some(signature_strip, |el, strip| el.child(strip))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .items_stretch()
                    .child(
                        // 有约束高度：虚拟化前提（§8 R3）。
                        div()
                            .w(px(FILE_LIST_WIDTH))
                            .flex_none()
                            .h_full()
                            .border_r_1()
                            .border_color(border)
                            .overflow_hidden()
                            .child(self.render_file_list(cx)),
                    )
                    .child(
                        // 必须有显式高度：h_flex 默认 cross-axis 居中，缺省
                        // 高度会让 Diff 空壳塌缩成 0 高（真机实测 diff 区空白）。
                        div()
                            .flex_1()
                            .h_full()
                            .min_h_0()
                            .min_w_0()
                            .child(self.render_diff_area(cx)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .border_t_1()
                    .border_color(border)
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(self.status.clone()),
                    )
                    .when_some(self.selection_text.clone(), |el, text| {
                        el.child(
                            div()
                                .flex_none()
                                .max_w(px(320.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(text),
                        )
                    }),
            )
    }

    fn header_text(&self) -> String {
        match &self.current {
            None => "Diff（只读）：未选中 commit".to_string(),
            Some(sel) => format!(
                "Diff · {} {}（{}）",
                sel.oid.hex_prefix(7),
                sel.subject,
                match &self.files {
                    FilesView::Ready(files) => format!("{} 个文件", files.len()),
                    FilesView::Loading => "文件列表加载中…".to_string(),
                    FilesView::Idle => "未加载".to_string(),
                    FilesView::Error(e) => format!("列表失败：{e}"),
                }
            ),
        }
    }

    fn render_file_list(&mut self, cx: &App) -> gpui_kit::Div {
        let muted = cx.theme().muted_foreground;
        match &self.files {
            FilesView::Idle => v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child("未选中 commit"),
            FilesView::Loading => v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child("正在拉取变更文件列表（--numstat）…"),
            FilesView::Error(e) => v_flex()
                .size_full()
                .p_2()
                .text_size(px(11.0))
                .text_color(muted)
                .child(SharedString::from(format!("列表失败：{e}"))),
            FilesView::Ready(_) => v_flex().size_full().child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(List::new(&self.file_list)),
            ),
        }
    }

    /// Diff 区域：骨架 / 就绪（GPUI Kit Diff）/ 降级提示 / 错误。
    fn render_diff_area(&mut self, cx: &App) -> gpui_kit::Div {
        let muted = cx.theme().muted_foreground;
        match &self.patch {
            PatchView::Idle => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(muted)
                .child("点选 commit 后在此显示只读 Diff（Split/Unified 可切换）"),
            PatchView::Loading => render_skeleton("正在后台加载并解析 diff…（首屏骨架，滚动不阻塞）"),
            PatchView::FullReady { plain_lines, .. } | PatchView::SingleReady { plain_lines, .. } => {
                let mut col = v_flex().size_full();
                if *plain_lines {
                    col = col.child(
                        div()
                            .px_2()
                            .py_0p5()
                            .text_size(px(11.0))
                            .text_color(rgb(0xe5b445))
                            .child("含超长行（>20k 字符）→ 已降级为纯行 diff（无词级/语法高亮）"),
                    );
                }
                col.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(self.app_diff.render()),
                )
            }
            PatchView::TooLarge { bytes_read } => v_flex()
                .size_full()
                .p_2()
                .gap_1()
                .text_size(px(12.0))
                .child(
                    div()
                        .text_color(rgb(0xe5b445))
                        .child(format!(
                            "该 commit 的 patch 超过 {} MiB（读到 {} MiB 即停，进程已终止）",
                            DIFF_DEGRADE_MAX_BYTES / (1024 * 1024),
                            bytes_read / (1024 * 1024),
                        )),
                )
                .child(
                    div().text_color(muted).text_size(px(11.0)).child(
                        "已降级：左侧文件列表照常可用；点选单个文件按需加载其 diff（同样有 20MB 上限）。",
                    ),
                ),
            PatchView::Binary { path } => v_flex()
                .size_full()
                .p_2()
                .gap_1()
                .text_size(px(12.0))
                .child(
                    div()
                        .text_color(rgb(0x9a6ee8))
                        .child(SharedString::from(format!("二进制文件：{path}"))),
                )
                .child(
                    div()
                        .text_color(muted)
                        .text_size(px(11.0))
                        .child("二进制文件不展示文本 diff。"),
                ),
            PatchView::Error(e) => v_flex()
                .size_full()
                .p_2()
                .text_size(px(12.0))
                .text_color(rgb(0xef6e5e))
                .child(SharedString::from(format!("Diff 加载失败：{e}"))),
        }
    }
}

/// 骨架屏（50k 级首屏）：静态灰条，0 计时器成本，后台解析期间可交互滚动。
fn render_skeleton(label: &str) -> gpui_kit::Div {
    let widths = [0.92, 0.78, 0.85, 0.62, 0.90, 0.71, 0.83, 0.58, 0.88, 0.74];
    v_flex()
        .size_full()
        .p_2()
        .gap_1()
        .child(
            div()
                .text_size(px(11.0))
                .text_color(rgb(0x8a9299))
                .child(SharedString::from(label)),
        )
        .children(widths.iter().enumerate().map(|(i, w)| {
            div()
                .h(px(10.0))
                .w(px(
                    (FILE_LIST_WIDTH + 400.0) * w + if i % 2 == 0 { 0.0 } else { 60.0 }
                ))
                .rounded_sm()
                .bg(rgb(0x232a36))
        }))
}

fn totals_of(files: &[ChangedFile]) -> (u32, u32) {
    let added = files.iter().filter_map(|f| f.added).sum();
    let deleted = files.iter().filter_map(|f| f.deleted).sum();
    (added, deleted)
}

/// 面板泵：hub（选中广播）+ 两条模型 revision 的 ≤10ms 轮询观测。
/// 面板释放（update 失败）即退出。
fn spawn_pump(window: &Window, cx: &mut Context<DiffPanelView>) {
    // spawn_in：拿到 window 以便在状态变化时 refresh()（强制呈现新帧）。
    cx.spawn_in(window, async move |this, cx| {
        loop {
            let applied = this.update_in(cx, |view, window, cx| {
                let changed = view.poll_once(cx);
                if changed {
                    // 无输入事件时实体 notify 不触发呈现；显式标记脏区。
                    window.refresh();
                }
                changed
            });
            if applied.is_err() {
                return;
            }
            cx.background_executor().timer(DIFF_PUMP_INTERVAL).await;
        }
    })
    .detach();
}

// ---------------------------------------------------------------------------
// bench 状态机（issue #19 实测埋点；`ui-workbench --diff-bench` 启用）
// ---------------------------------------------------------------------------

/// bench 全局配置（main.rs 构建夹具仓库后设置）。
pub struct DiffBenchRun {
    /// 普通 commit（diff ≤2000 行）。
    pub small: Oid,
    /// 大 commit（50k 行 diff）。
    pub large: Oid,
    /// 大 commit 的主文件路径（脚本化滚动目标）。
    pub large_path: String,
    /// 大 commit 的新增行数（滚动范围）。
    pub large_added: usize,
}

impl gpui_kit::Global for DiffBenchRun {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffBenchPhase {
    /// 等 commit 流加载完。
    WaitCommits,
    /// 选中普通 commit → 等 patch 就绪。
    SmallSelected,
    /// 重选同一 commit（缓存路径）→ 测命中。
    SmallCached,
    /// 切 Unified 并保持（截图窗口）。
    ToggleUnified,
    /// 折叠上下文并保持（截图窗口）。
    ToggleCollapse,
    /// 选中大 commit → 测骨架首帧 + 解析就绪。
    LargeSelected,
    /// 脚本化滚动（帧耗时采样）。
    LargeScroll,
    /// 报告已打印，保留窗口供外部采样。
    Done,
}

struct DiffBenchState {
    phase: DiffBenchPhase,
    phase_at: Instant,
    frames: Vec<(Instant, f64)>,
    /// 上一 tick 里发生了 select（本 tick 是其后渲染完成的第一个帧回调）。
    frame_pending: bool,
    small_select_at: Option<Instant>,
    small_applied_ms: Option<f64>,
    small_first_frame_ms: Option<f64>,
    cached_select_at: Option<Instant>,
    cached_applied_ms: Option<f64>,
    cached_first_frame_ms: Option<f64>,
    large_select_at: Option<Instant>,
    skeleton_first_frame_ms: Option<f64>,
    large_applied_ms: Option<f64>,
    large_parse: Option<(f64, f64)>,
    scroll_line: usize,
    scroll_start_frame: usize,
    scroll_frames: usize,
    scroll_events: usize,
    done_at: Option<Instant>,
}

impl DiffBenchState {
    fn new() -> Self {
        Self {
            phase: DiffBenchPhase::WaitCommits,
            phase_at: Instant::now(),
            frames: Vec::new(),
            frame_pending: false,
            small_select_at: None,
            small_applied_ms: None,
            small_first_frame_ms: None,
            cached_select_at: None,
            cached_applied_ms: None,
            cached_first_frame_ms: None,
            large_select_at: None,
            skeleton_first_frame_ms: None,
            large_applied_ms: None,
            large_parse: None,
            scroll_line: 0,
            scroll_start_frame: 0,
            scroll_frames: 0,
            scroll_events: 0,
            done_at: None,
        }
    }

    fn set_phase(&mut self, phase: DiffBenchPhase) {
        self.phase = phase;
        self.phase_at = Instant::now();
    }

    /// poll_once 里观测模型：把「payload 已应用」的时间记下来。
    fn observe_models(
        &mut self,
        patch: &PatchView,
        _session: &Arc<CommitGraphSession>,
        current: Option<&CommitSelection>,
    ) {
        match self.phase {
            DiffBenchPhase::SmallSelected => {
                if matches!(
                    patch,
                    PatchView::FullReady { .. } | PatchView::SingleReady { .. }
                ) && self.small_applied_ms.is_none()
                    && let Some(t0) = self.small_select_at
                {
                    self.small_applied_ms = Some(ms_since(t0));
                    println!(
                        "DIFFBENCH small_applied_ms={:.2}",
                        self.small_applied_ms.unwrap()
                    );
                }
            }
            DiffBenchPhase::SmallCached => {
                if matches!(
                    patch,
                    PatchView::FullReady { .. } | PatchView::SingleReady { .. }
                ) && self.cached_applied_ms.is_none()
                    && let Some(t0) = self.cached_select_at
                {
                    self.cached_applied_ms = Some(ms_since(t0));
                    println!(
                        "DIFFBENCH cached_applied_ms={:.2}",
                        self.cached_applied_ms.unwrap()
                    );
                }
            }
            DiffBenchPhase::LargeSelected => {
                if matches!(
                    patch,
                    PatchView::FullReady { .. } | PatchView::SingleReady { .. }
                ) && self.large_applied_ms.is_none()
                    && let Some(t0) = self.large_select_at
                {
                    self.large_applied_ms = Some(ms_since(t0));
                    println!(
                        "DIFFBENCH large_applied_ms={:.2}",
                        self.large_applied_ms.unwrap()
                    );
                }
                let _ = current;
            }
            _ => {}
        }
    }

    fn record_scroll_event(&mut self) {
        self.scroll_events += 1;
    }

    fn scroll_deltas(&self) -> Vec<f64> {
        self.frames
            .iter()
            .skip(self.scroll_start_frame)
            .take(self.scroll_frames)
            .map(|(_, delta)| *delta)
            .filter(|delta| *delta > 0.0)
            .collect()
    }

    fn percentile_of_scroll(&self, p: f64) -> Option<f64> {
        let mut deltas = self.scroll_deltas();
        if deltas.is_empty() {
            return None;
        }
        deltas.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ix = ((deltas.len() as f64 - 1.0) * p).round() as usize;
        Some(deltas[ix.min(deltas.len() - 1)])
    }

    fn phase_label(&self) -> Option<String> {
        Some(format!("bench:{:?}", self.phase))
    }

    fn print_report(&self) {
        println!("DIFFBENCH report begin");
        if let Some(v) = self.small_applied_ms {
            println!("DIFFBENCH small_select_to_applied_ms={v:.2}");
        }
        if let Some(v) = self.small_first_frame_ms {
            println!("DIFFBENCH small_select_to_first_frame_ms={v:.2}");
        }
        if let Some(v) = self.cached_applied_ms {
            println!("DIFFBENCH cached_select_to_applied_ms={v:.2}");
        }
        if let Some(v) = self.cached_first_frame_ms {
            println!("DIFFBENCH cached_select_to_first_frame_ms={v:.2}");
        }
        if let Some(v) = self.skeleton_first_frame_ms {
            println!("DIFFBENCH large_skeleton_first_frame_ms={v:.2}");
        }
        if let Some(v) = self.large_applied_ms {
            println!("DIFFBENCH large_select_to_applied_ms={v:.2}");
        }
        if let Some((load, parse)) = self.large_parse {
            println!("DIFFBENCH large_load_ms={load:.2} parse_ms={parse:.2}");
        }
        let deltas = self.scroll_deltas();
        println!("DIFFBENCH scroll_frames={}", deltas.len());
        if let Some(p99) = self.percentile_of_scroll(0.99) {
            let p50 = self.percentile_of_scroll(0.50).unwrap_or(0.0);
            println!("DIFFBENCH scroll_frame_p50_ms={p50:.2}");
            println!("DIFFBENCH scroll_frame_p99_ms={p99:.2}");
            println!("DIFFBENCH scroll_fps_median_est={:.1}", 1000.0 / p50);
        }
        println!("DIFFBENCH scroll_events={}", self.scroll_events);
        println!("DIFFBENCH done");
    }
}

/// bench 每帧节拍：记录帧间隔、按相位推进脚本（选择 → 缓存重选 → 切模式 →
/// 折叠 → 大 commit → 滚动 → 报告 → 2.5s 后关窗）。
fn diff_bench_tick(panel: WeakEntity<DiffPanelView>, window: &mut Window, cx: &mut App) {
    let now = Instant::now();
    // 帧边界：上一 tick 若刚发生 select，则本帧是 select 后渲染完成的
    // 第一帧（on_next_frame 语义保证 tick 在帧渲染完成后执行）。
    let mut frame_boundary = false;
    let _ = panel.update(cx, |this, _cx| {
        if let Some(bench) = this.bench.as_mut() {
            frame_boundary = std::mem::take(&mut bench.frame_pending);
            let delta = bench
                .frames
                .last()
                .map(|(t, _)| now.duration_since(*t).as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            bench.frames.push((now, delta));
        }
    });

    let phase = panel
        .read_with(cx, |this, _| {
            this.bench.as_ref().map(|b| (b.phase, b.phase_at))
        })
        .unwrap_or(None);

    let Some((phase, phase_at)) = phase else {
        return;
    };
    // 相位内的最短保持时长（给截图/外部观察留窗口；测量点都在 hold 之前，
    // 不影响计时口径）。
    const HOLD_MS: u64 = 2400;
    let held = phase_at.elapsed() >= Duration::from_millis(HOLD_MS);

    match phase {
        DiffBenchPhase::WaitCommits => {
            let ready = panel
                .read_with(cx, |this, _| {
                    this.session.session().commit_snapshot().is_complete()
                })
                .unwrap_or(false);
            if ready {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    let Some(run) = cx.try_global::<DiffBenchRun>() else {
                        return;
                    };
                    let oid = run.small;
                    println!("DIFFBENCH select small {}", oid.hex_prefix(7));
                    bench.small_select_at = Some(Instant::now());
                    bench.set_phase(DiffBenchPhase::SmallSelected);
                    bench.frame_pending = true;
                    this.select_commit(
                        CommitSelection {
                            generation: 0,
                            oid,
                            base: None,
                            subject: "bench small commit".into(),
                        },
                        cx,
                    );
                });
            }
        }
        DiffBenchPhase::SmallSelected => {
            // 应用 + 首帧时间记录后重选（缓存路径）。
            let applied = panel
                .read_with(cx, |this, _| {
                    this.bench.as_ref().map(|b| b.small_applied_ms.is_some())
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            if applied {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    if bench.small_first_frame_ms.is_none() {
                        return; // 等下一帧再走（首帧时间由下一帧回调记录）
                    }
                    let Some(run) = cx.try_global::<DiffBenchRun>() else {
                        return;
                    };
                    println!("DIFFBENCH reselect small (cache)");
                    bench.cached_select_at = Some(Instant::now());
                    bench.set_phase(DiffBenchPhase::SmallCached);
                    bench.frame_pending = true;
                    this.select_commit(
                        CommitSelection {
                            generation: 0,
                            oid: run.small,
                            base: None,
                            subject: "bench small commit".into(),
                        },
                        cx,
                    );
                });
            }
        }
        DiffBenchPhase::SmallCached => {
            let applied = panel
                .read_with(cx, |this, _| {
                    this.bench.as_ref().map(|b| b.cached_applied_ms.is_some())
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            let framed = panel
                .read_with(cx, |this, _| {
                    this.bench
                        .as_ref()
                        .map(|b| b.cached_first_frame_ms.is_some())
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            if applied && framed && held {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    bench.set_phase(DiffBenchPhase::ToggleUnified);
                    let mode = this.app_diff.toggle_mode(cx);
                    println!("DIFFBENCH toggle mode -> {mode:?}");
                    this.set_status(format!("已切换到 {mode:?} 视图（bench）"));
                    cx.notify();
                });
            }
        }
        DiffBenchPhase::ToggleUnified => {
            if held {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    bench.set_phase(DiffBenchPhase::ToggleCollapse);
                    this.app_diff.collapse_all(cx);
                    println!("DIFFBENCH collapse context");
                    this.set_status("已折叠上下文（默认 3 行）（bench）");
                    cx.notify();
                });
            }
        }
        DiffBenchPhase::ToggleCollapse => {
            if held {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    let Some(run) = cx.try_global::<DiffBenchRun>() else {
                        return;
                    };
                    println!("DIFFBENCH select large {}", run.large.hex_prefix(7));
                    bench.large_select_at = Some(Instant::now());
                    bench.set_phase(DiffBenchPhase::LargeSelected);
                    bench.frame_pending = true;
                    this.select_commit(
                        CommitSelection {
                            generation: 0,
                            oid: run.large,
                            base: None,
                            subject: "bench large commit (50k lines)".into(),
                        },
                        cx,
                    );
                });
            }
        }
        DiffBenchPhase::LargeSelected => {
            let applied = panel
                .read_with(cx, |this, _| {
                    this.bench.as_ref().map(|b| b.large_applied_ms.is_some())
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            if applied && held {
                let _ = panel.update(cx, |this, cx| {
                    let Some(bench) = this.bench.as_mut() else {
                        return;
                    };
                    bench.set_phase(DiffBenchPhase::LargeScroll);
                    bench.scroll_line = 0;
                    bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                    cx.notify();
                });
            }
        }
        DiffBenchPhase::LargeScroll => {
            let total = panel
                .read_with(cx, |_this, cx| {
                    cx.try_global::<DiffBenchRun>()
                        .map(|run| (run.large_path.clone(), run.large_added))
                })
                .unwrap_or(None);
            let mut done = false;
            let _ = panel.update(cx, |this, cx| {
                let Some(bench) = this.bench.as_mut() else {
                    return;
                };
                let Some((path, total_lines)) = total else {
                    return;
                };
                if bench.scroll_frames == 0 {
                    bench.scroll_start_frame = bench.frames.len().saturating_sub(1);
                }
                bench.scroll_line = (bench.scroll_line + 400).min(total_lines.saturating_sub(1));
                this.app_diff
                    .scroll_to_line(&path, bench.scroll_line.max(1), cx);
                bench.scroll_frames += 1;
                // 兜底：最多 200 帧。
                done =
                    bench.scroll_frames > 200 || bench.scroll_line >= total_lines.saturating_sub(1);
                cx.notify();
            });
            if done {
                let _ = panel.update(cx, |this, _cx| {
                    if let Some(bench) = this.bench.as_mut()
                        && bench.phase == DiffBenchPhase::LargeScroll
                    {
                        bench.set_phase(DiffBenchPhase::Done);
                        bench.print_report();
                        bench.done_at = Some(Instant::now());
                    }
                });
            }
        }
        DiffBenchPhase::Done => {}
    }

    // 首帧时间记录（各选择相位后的第一次帧回调）+ 收尾关窗。
    let mut keep_ticking = false;
    let _ = panel.update(cx, |this, _cx| {
        let Some(bench) = this.bench.as_mut() else {
            return;
        };
        if frame_boundary
            && bench.phase == DiffBenchPhase::SmallSelected
            && let Some(small_select_at) = bench.small_select_at
            && bench.small_first_frame_ms.is_none()
        {
            bench.small_first_frame_ms = Some(ms_since(small_select_at));
            println!(
                "DIFFBENCH small_first_frame_ms={:.2}",
                bench.small_first_frame_ms.unwrap()
            );
        }
        if frame_boundary
            && bench.phase == DiffBenchPhase::SmallCached
            && let Some(cached_select_at) = bench.cached_select_at
            && bench.cached_first_frame_ms.is_none()
        {
            bench.cached_first_frame_ms = Some(ms_since(cached_select_at));
            println!(
                "DIFFBENCH cached_first_frame_ms={:.2}",
                bench.cached_first_frame_ms.unwrap()
            );
        }
        if frame_boundary
            && bench.phase == DiffBenchPhase::LargeSelected
            && let Some(large_select_at) = bench.large_select_at
            && bench.skeleton_first_frame_ms.is_none()
        {
            bench.skeleton_first_frame_ms = Some(ms_since(large_select_at));
            println!(
                "DIFFBENCH large_skeleton_first_frame_ms={:.2}",
                bench.skeleton_first_frame_ms.unwrap()
            );
        }
        // 大 commit 解析耗时：payload 的 load/parse 由 apply_patch 写进
        // 状态文本；这里从 patch 载荷直接取。
        if bench.large_parse.is_none()
            && bench.large_applied_ms.is_some()
            && let VmDiffState::Ready(snap) = this.bridge.patch_model().snapshot()
            && let PatchContent::FullCommit { .. } = snap.payload().content
        {
            bench.large_parse = Some((snap.payload().load_ms, snap.payload().parse_ms));
        }
        match bench.done_at {
            Some(done_at) if done_at.elapsed() > Duration::from_millis(2500) => {
                window.remove_window();
            }
            Some(_) | None => keep_ticking = true,
        }
    });
    if keep_ticking {
        window.on_next_frame(move |window, cx| diff_bench_tick(panel, window, cx));
    }
}

// ---------------------------------------------------------------------------
// 单元测试（纯逻辑：numstat 解析 / patch 分析 / 缓存 LRU / git 运行器）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(path: &str, added: Option<u32>, deleted: Option<u32>) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            old_path: None,
            added,
            deleted,
            binary: added.is_none(),
        }
    }

    #[test]
    fn numstat_z_parses_counts_paths_binary_and_rename() {
        let input = b"12\t3\tsrc/lib.rs\0-\t-\tlogo.png\0".to_vec();
        let input = {
            // rename 条目：add\tdel\t\0old\0new
            let mut v = input;
            v.extend_from_slice(b"0\t8\t\0old/name.txt\0new/name.txt\0");
            v
        };
        let files = parse_numstat_z(&input).expect("parse");
        assert_eq!(
            files,
            vec![
                changed("src/lib.rs", Some(12), Some(3)),
                changed("logo.png", None, None),
                ChangedFile {
                    path: "new/name.txt".into(),
                    old_path: Some("old/name.txt".into()),
                    added: Some(0),
                    deleted: Some(8),
                    binary: false,
                },
            ]
        );
    }

    #[test]
    fn numstat_z_empty_input_is_empty_list() {
        assert_eq!(parse_numstat_z(b"").unwrap(), Vec::new());
        assert_eq!(parse_numstat_z(b"\0").unwrap(), Vec::new());
    }

    #[test]
    fn numstat_z_rejects_malformed_entry() {
        assert!(parse_numstat_z(b"no-tabs-here\0").is_err());
        assert!(parse_numstat_z(b"x\ty\tp\0").is_err());
    }

    #[test]
    fn analyze_flags_long_lines_and_binary() {
        let long = "x".repeat(DIFF_DEGRADE_MAX_LINE_LEN + 1);
        let patch = format!(
            "diff --git a/big.txt b/big.txt\n--- a/big.txt\n+++ b/big.txt\n@@ -1,2 +1,2 @@\n-old\n+{long}\n"
        );
        let parsed = diff_core::parse_patch(&patch).expect("parse");
        let analysis = analyze_core_patch(&parsed);
        assert!(analysis.plain_lines, "超长行应触发纯行 diff 降级");
        assert!(analysis.max_line_len > DIFF_DEGRADE_MAX_LINE_LEN);

        let binary_patch = concat!(
            "diff --git a/blob.bin b/blob.bin\n",
            "index 111..222 100644\n",
            "Binary files a/blob.bin and b/blob.bin differ\n",
        );
        let parsed = diff_core::parse_patch(binary_patch).expect("parse binary");
        let analysis = analyze_core_patch(&parsed);
        assert!(analysis.metas[0].is_binary);
        assert!(!analysis.plain_lines);
    }

    #[test]
    fn analyze_counts_additions_deletions() {
        let patch = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,3 +1,4 @@\n",
            " ctx\n",
            "-del\n",
            "+add1\n",
            "+add2\n",
            " tail\n",
        );
        let parsed = diff_core::parse_patch(patch).expect("parse");
        let analysis = analyze_core_patch(&parsed);
        assert_eq!(analysis.metas[0].added, 2);
        assert_eq!(analysis.metas[0].deleted, 1);
        assert_eq!(analysis.metas[0].hunks, 1);
    }

    #[test]
    fn diff_cache_lru_evicts_oldest() {
        let mut cache = DiffCache::new(2, u64::MAX);
        let a = Oid::from_hex(&"a".repeat(40)).unwrap();
        let b = Oid::from_hex(&"b".repeat(40)).unwrap();
        let c = Oid::from_hex(&"c".repeat(40)).unwrap();
        let files = Arc::new(vec![changed("f", Some(1), Some(0))]);
        cache.insert_list(a, None, Arc::clone(&files), 1.0);
        cache.insert_list(b, None, Arc::clone(&files), 2.0);
        assert!(cache.get_list(a, None).is_some());
        // 触碰 a 后插入 c：应淘汰最久未用的 b。
        cache.insert_list(c, None, Arc::clone(&files), 3.0);
        assert!(cache.get_list(a, None).is_some(), "刚触碰的 a 不应被淘汰");
        assert!(cache.get_list(b, None).is_none(), "最久未用的 b 应被淘汰");
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn diff_cache_patch_bytes_budget_evicts() {
        let mut cache = DiffCache::new(100, 100);
        let a = Oid::from_hex(&"a".repeat(40)).unwrap();
        let b = Oid::from_hex(&"b".repeat(40)).unwrap();
        let big = PatchContent::FullCommit {
            files: Arc::new(Vec::new()),
            meta: Arc::new(Vec::new()),
            patch_bytes: 80,
            plain_lines: false,
        };
        cache.insert_patch(a, None, big.clone(), 1.0, 1.0);
        cache.insert_patch(b, None, big.clone(), 1.0, 1.0);
        // 160 bytes > 100 预算 → 先插的 a 被淘汰。
        assert!(cache.get_patch(b, None).is_some());
        assert!(cache.get_patch(a, None).is_none());
    }

    #[test]
    fn too_large_payloads_are_not_cached() {
        let mut cache = DiffCache::new(10, u64::MAX);
        let a = Oid::from_hex(&"a".repeat(40)).unwrap();
        cache.insert_patch(
            a,
            None,
            PatchContent::TooLarge { bytes_read: 1024 },
            1.0,
            0.0,
        );
        assert!(cache.get_patch(a, None).is_none(), "降级结果不得进缓存");
    }

    #[test]
    fn hub_publish_and_take_if_newer() {
        let hub = SelectionHub::default();
        assert_eq!(hub.take_if_newer(&mut 0), None);
        let oid = Oid::from_hex(&"1".repeat(40)).unwrap();
        let generation = hub.publish(oid, None, "s");
        assert_eq!(generation, 1);
        let mut seen = 0;
        let sel = hub.take_if_newer(&mut seen).expect("take");
        assert_eq!(sel.oid, oid);
        assert_eq!(sel.subject, "s");
        assert_eq!(seen, 1);
        assert!(hub.take_if_newer(&mut seen).is_none(), "同代不得重复取走");
    }

    #[test]
    fn selection_status_text_is_stable() {
        // PatchView / FilesView 枚举的 Debug 形状固化（状态栏依赖）。
        assert!(format!("{:?}", PatchView::Idle).contains("Idle"));
        assert!(format!("{:?}", FilesView::Loading).contains("Loading"));
    }
}
