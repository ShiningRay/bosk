//! remote 执行器（issue #27：fetch / pull / push 的流式进度、取消与凭据助手）。
//!
//! 依据 docs/plan.md §6.2「所有写操作」行（**系统 `git` CLI 子进程，参数
//! 数组传递，绝不拼 shell 字符串**）与「凭据与交互」行、§8 R5（子进程/
//! 网络交互卡死防线），对应 [`crate::write`] 定下的 Phase 2 写路径边界。
//! 本模块是 remote 子集的 CLI 执行器；staging 等其余写路径留给 #22。
//!
//! # 为什么落在 git-engine 内而不是新 crate
//! workspace 成员是 `crates/*` glob（新 crate 无需改根 Cargo.toml），但
//! remote 执行器是 [`crate::write::GitWriteEngine`] 边界的 Phase 2 子集，
//! 且必须复用 `crate::proc` 里已实证的 Windows 进程树机制（exec-path
//! 直连 + Job Object，PR #76 的教训）。同 crate 内共享，不新增公共 crate
//! 面；后续若要拆 `git-cli`，把 `crate::proc` 与本模块整体搬走即可。
//!
//! # 行为契约
//! 1. **argv 数组**：所有命令经 [`Command::args`] 传递；不存在任何 shell
//!    字符串拼接。`GitRemote::plan_fetch/plan_pull/plan_push` 返回的 argv
//!    即实际执行的命令，
//!    可直接用于 dry-run 与日志。
//! 2. **流式进度**：`--progress`；stderr 的 `\r`/`\n` 进度行被解析成
//!    结构化 [`ProgressEvent`]（phase / 计数 / 百分比 / 吞吐），与未知行
//!    的 [`RemoteEvent::Log`] 透传一起经回调实时送出（回调在调用线程上
//!    被驱动，UI 侧自行聚合）。
//! 3. **取消 / 超时**：[`RunOptions::cancel`]（复用 task-scheduler 的
//!    [`CancelToken`]）或 [`RunOptions::timeout`] 触发时 kill 整棵进程树
//!    （Windows Job Object / Unix 进程组，见 `crate::proc`）并 `wait`
//!    回收——无僵尸。[`task_scheduler::subprocess::run_cancelable`] 不
//!    暴露 `Child` 管道、无法接流式进度，故这里实现同一语义的等价机制。
//! 4. **凭据**：子进程环境强制 `GIT_TERMINAL_PROMPT=0`（绝不等待看不见
//!    的终端提示）；提供 [`CredentialProvider`] trait，经本机临时目录上的
//!    `GIT_ASKPASS` sh 桥（helper 进程 + 文件握手）回调主程序——提示文本
//!    可直接展示给用户弹窗；OS keychain 存储经 [`CredentialStore`] 抽象
//!    （[`KeyringCredentialStore`] = keyring crate，Windows/macOS/Linux）。
//!    **凭据明文绝不写日志/错误**：所有来自 git 输出的消息先过
//!    [`redact_url_credentials`]。SSH 认证走系统 ssh-agent / `SSH_ASKPASS`，
//!    本层不接管（继承用户环境）。
//!
//! # 结果分类
//! [`RemoteOutcome`] 覆盖能从 git 退出码 + 输出稳定判定的粒度：
//! up-to-date / fetched / fast-forward / rebased / merged / pushed，
//! 以及 rejected（非快进、ff-only 不可满足、force-with-lease stale）、
//! auth-failed、conflict。判定不了的基础设施失败走 [`RemoteError`]。
//!
//! # 关于 `git pull --rebase --autostash`（plan §10.5 要求实测）
//! 实测结论（`tests/remote_e2e.rs::pull_rebase_autostash_*`，真 git）：
//! `--rebase --autostash` 会先 stash 未提交改动、rebase 完成（含快进）后
//! 自动重放 stash，工作区改动完好保留；rebase 失败时 stash 也会被恢复。
//! 语义安全，**可作为可选项**（[`PullOptions::autostash`]，默认关）；
//! 默认仍不开启——plan §10.5 的显式 stash 状态机每一步状态可见、可寻回，
//! 与「崩溃后可寻回」的红线一致。dirty 工作区 + `--rebase`（无 autostash）
//! 会被 git 拒绝（"cannot rebase: You have unstaged changes"），分类为
//! [`RemoteError::Git`] 并保留原话。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use task_scheduler::CancelToken;

use crate::proc::{resolve_direct_git, spawn_contained};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 单条 stderr/stdout 捕获上限（分类与错误信息用；超限截断并标记）。
const CAPTURE_CAP_BYTES: usize = 256 * 1024;
/// askpass 桥 watcher 的轮询间隔。
const ASKPASS_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// askpass 桥脚本内等待答案的上限（600 × 50ms；watcher 未答 → 脚本 exit 1）。
const ASKPASS_SCRIPT_ROUNDS: u32 = 600;

/// askpass 桥临时目录序号：并行 git 操作在同一时钟 tick 安装桥时也要唯一。
static ASKPASS_SEQ: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// remote 操作的失败模型。能从 git 输出稳定判定的业务失败（被拒/认证/
/// 冲突）不算错误——它们是 [`RemoteOutcome`]；这里只收基础设施失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteError {
    /// git 进程无法启动（二进制缺失、仓库路径不存在等）。
    Spawn { message: String },
    /// 被取消：进程树已终止并回收（无僵尸）。
    Cancelled,
    /// 超时：进程树已终止并回收（无僵尸）。
    Timeout { timeout: Duration },
    /// git 失败但未能归类（stderr 已脱敏；exit code 为 spawn 后无法取得
    /// 时是 `None`）。
    Git {
        exit_code: Option<i32>,
        message: String,
    },
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { message } => write!(f, "git-engine remote spawn: {message}"),
            Self::Cancelled => write!(f, "git-engine remote: cancelled"),
            Self::Timeout { timeout } => {
                write!(f, "git-engine remote: timed out after {timeout:?}")
            }
            Self::Git { exit_code, message } => {
                write!(
                    f,
                    "git-engine remote: git failed (exit {exit_code:?}): {message}"
                )
            }
        }
    }
}

impl std::error::Error for RemoteError {}

/// 把 URL userinfo（`scheme://user:pass@host/…`）整体脱敏为 `***@host…`。
///
/// 防线不依赖 git 自身的输出纪律：任何进入错误/结果消息的文本都先过这里，
/// 保证凭据明文绝不进日志/崩溃报告（plan §6.2 凭据行）。
pub fn redact_url_credentials(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            out.push_str("://");
            i += 3;
            let start = i;
            let mut at = None;
            while i < bytes.len() && !matches!(bytes[i], b'/' | b'?' | b'#') {
                if bytes[i] == b'@' {
                    at = Some(i);
                }
                i += 1;
            }
            // userinfo 里明写过的凭据（含 user 本身）一律 ***。
            match at {
                Some(at) => {
                    out.push_str("***@");
                    out.push_str(&text[at + 1..i]);
                }
                None => out.push_str(&text[start..i]),
            }
        } else {
            let len = utf8_char_len(bytes[i]);
            let end = (i + len).min(bytes.len());
            out.push_str(&text[i..end]);
            i = end;
        }
    }
    out
}

fn utf8_char_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// 结果与事件
// ---------------------------------------------------------------------------

/// 一次 fetch/pull/push 的可判定结果（含"成功但有业务后果"的形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteOutcome {
    /// 无变化（远端与本地一致）。
    UpToDate,
    /// fetch：远端有更新并已取回（refs/对象更新）。
    Fetched,
    /// pull：快进。
    FastForward,
    /// pull --rebase：本地提交重放完成。
    Rebased,
    /// pull（merge 策略）：产生 merge 提交。
    Merged,
    /// push：推送成功（含新分支 / set-upstream）。
    Pushed,
    /// 被拒：非快进、`--ff-only` 不可满足、`--force-with-lease` stale 等。
    Rejected { message: String },
    /// 认证失败（未提供/错误凭据、终端提示被禁用、SSH 公钥被拒）。
    AuthFailed { message: String },
    /// pull 产生冲突（merge/rebase 停在中途，等用户解决）。
    Conflict { message: String },
}

impl RemoteOutcome {
    /// 是否属于"操作完成且达成目标"（与 [`Self::Rejected`] 等业务失败相对）。
    pub fn is_success(&self) -> bool {
        matches!(
            self,
            Self::UpToDate
                | Self::Fetched
                | Self::FastForward
                | Self::Rebased
                | Self::Merged
                | Self::Pushed
        )
    }

    /// 稳定的短标签（汇总表 / 日志用）。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UpToDate => "up-to-date",
            Self::Fetched => "fetched",
            Self::FastForward => "fast-forward",
            Self::Rebased => "rebased",
            Self::Merged => "merged",
            Self::Pushed => "pushed",
            Self::Rejected { .. } => "rejected",
            Self::AuthFailed { .. } => "auth-failed",
            Self::Conflict { .. } => "conflict",
        }
    }
}

/// 流式事件：结构化进度或未知行透传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEvent {
    Progress(ProgressEvent),
    /// 未能结构化解析的行（含 `remote:` 前缀注释、fetch/pull/push 的
    /// ref 更新摘要行等），已按 UTF-8 lossy 解码，原样交给 UI/日志。
    Log(String),
}

/// 进度阶段（git --progress stderr 的已知前缀）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressPhase {
    Enumerating,
    Counting,
    Compressing,
    /// `Total N (delta D), …` 汇总行。
    Total,
    Receiving,
    Resolving,
    Writing,
    /// pull/checkout 落盘工作区文件。
    Updating,
    Unpacking,
}

/// 一条结构化进度（一个 `\r`/`\n` 分隔的 stderr 片段）。
///
/// `raw` 保留原始行（含 `remote: ` 前缀时原样），供 UI 兜底展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub phase: ProgressPhase,
    /// 当前计数（"23% (34/148)" 的 34；"5, done." 的 5；"Total 3" 的 3）。
    pub done: Option<u64>,
    /// 分母（"34/148" 的 148）。
    pub total: Option<u64>,
    /// 百分比（git 输出的整数；无百分比行为 `None`）。
    pub percent: Option<u8>,
    /// "| 456.00 KiB/s" 的速度段（原样字符串）。
    pub throughput: Option<String>,
    /// 行以 "done." 结尾（该阶段完成）。
    pub finished: bool,
    pub raw: String,
}

/// 解析一条 stderr 片段为结构化进度；未知行返回 `None`（调用方转 Log）。
///
/// `remote: ` 前缀的服务端进度（如 `remote: Counting objects: …`）剥前缀
/// 后同样解析，`raw` 保留完整原文。
pub(crate) fn parse_progress_line(line: &str) -> Option<ProgressEvent> {
    let trimmed = line.trim_matches(|c: char| c == ' ' || c == '\t');
    let body = match trimmed.strip_prefix("remote:") {
        Some(rest) => rest.trim_start(),
        None => trimmed,
    };
    let mut event = parse_progress_body(body)?;
    event.raw = trimmed.to_string();
    Some(event)
}

fn parse_progress_body(body: &str) -> Option<ProgressEvent> {
    // "Total 3 (delta 1), reused 2 (delta 0), pack-reused 0"（无冒号）。
    if let Some(rest) = body.strip_prefix("Total ") {
        let first = rest.split([' ', ',']).find(|s| !s.is_empty())?;
        let done = first.parse::<u64>().ok()?;
        return Some(ProgressEvent {
            phase: ProgressPhase::Total,
            done: Some(done),
            total: None,
            percent: None,
            throughput: None,
            finished: false,
            raw: String::new(),
        });
    }
    let (name, rest) = body.split_once(':')?;
    let phase = match name.trim() {
        "Enumerating objects" => ProgressPhase::Enumerating,
        "Counting objects" => ProgressPhase::Counting,
        "Compressing objects" => ProgressPhase::Compressing,
        "Receiving objects" => ProgressPhase::Receiving,
        "Resolving deltas" => ProgressPhase::Resolving,
        "Writing objects" => ProgressPhase::Writing,
        "Updating files" => ProgressPhase::Updating,
        "Unpacking objects" => ProgressPhase::Unpacking,
        _ => return None,
    };
    let rest = rest.trim();
    let finished = rest.ends_with("done.");
    let mut done = None;
    let mut total = None;
    let mut percent = None;
    let mut throughput = None;

    let rest = rest.trim_end_matches("done.").trim_end_matches([',', ' ']);
    // 形态 A：`NN% (d/t), <size> | <speed>`
    if let Some((pct_str, tail)) = split_percent(rest) {
        percent = pct_str.parse::<u8>().ok();
        let tail = tail.trim_start();
        let tail = tail.trim_start_matches('(');
        if let Some((counts, after)) = tail.split_once('/') {
            let (d, after) = after.split_once(')')?;
            done = counts.trim().parse::<u64>().ok();
            total = d.trim().parse::<u64>().ok();
            let after = after.trim_start_matches(',').trim();
            if let Some((_, speed)) = after.split_once('|') {
                throughput = Some(speed.trim().to_string());
            }
        }
    } else {
        // 形态 B：`N, done.` / `N (delta 1), reused …`
        let first = rest.split([',', ' ', '(']).find(|s| !s.is_empty())?;
        done = first.parse::<u64>().ok();
    }
    Some(ProgressEvent {
        phase,
        done,
        total,
        percent,
        throughput,
        finished,
        raw: String::new(),
    })
}

/// `rest` 以 `NN%` 开头时返回 (NN, 剩余)。
fn split_percent(rest: &str) -> Option<(&str, &str)> {
    let digits_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits_end == 0 {
        return None;
    }
    let after = rest[digits_end..].strip_prefix('%')?;
    let after = after.strip_prefix(' ').unwrap_or(after);
    Some((&rest[..digits_end], after))
}

// ---------------------------------------------------------------------------
// 选项
// ---------------------------------------------------------------------------

/// `git fetch` 参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOptions {
    /// 远端名（默认 `origin`）。
    pub remote: String,
    /// 可选 refspec（如 `refs/heads/main:refs/remotes/origin/main`；
    /// `None` = 远端默认 fetch 规则）。
    pub refspec: Option<String>,
    /// `--prune`：同步删除远端已不存在的 remote-tracking refs。
    pub prune: bool,
    /// `--all`：抓取所有已配置的远端（此时忽略 `remote` 与 `refspec`）。
    ///
    /// 对应 docs/plan.md §10.12 定时 fetch 的默认动作 `git fetch --all --prune`；
    /// 为 false 时保持原行为（`git fetch [--prune] <remote> [<refspec>]`）。
    pub all_remotes: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            refspec: None,
            prune: false,
            all_remotes: false,
        }
    }
}

/// pull 合入策略（plan §6.2「pull 策略 / `--rebase --autostash` 实测确认」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PullStrategy {
    /// `--ff-only`：只能快进，否则拒绝（最安全，批量场景默认）。
    #[default]
    FfOnly,
    /// `--rebase`（可选叠加 [`PullOptions::autostash`]）。
    Rebase,
    /// merge（`--no-rebase`）：允许产生 merge 提交。
    Merge,
}

/// `git pull` 参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOptions {
    pub remote: String,
    /// 可选分支名；`None` = 当前分支的上游。
    pub branch: Option<String>,
    pub strategy: PullStrategy,
    /// 仅 Rebase 生效：`--autostash`（实测语义见模块文档；默认关，
    /// 对齐 plan §10.5 显式状态机）。
    pub autostash: bool,
}

impl Default for PullOptions {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            branch: None,
            strategy: PullStrategy::default(),
            autostash: false,
        }
    }
}

/// `git push` 参数。
///
/// **本结构没有 force 途径**：非快进被拒时唯一出口是显式
/// [`PushOptions::force_with_lease`]（plan §8 R5 / §10.5「绝不自动 force」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOptions {
    pub remote: String,
    pub branch: String,
    /// 远端分支名（`None` = 同名）。
    pub remote_branch: Option<String>,
    /// `--set-upstream`（首次推送建立 tracking）。
    pub set_upstream: bool,
    /// 仅显式开启时追加 `--force-with-lease`（比 `--force` 安全：远端若被
    /// 他人更新则仍被拒）。默认 false；没有任何隐式开启路径。
    pub force_with_lease: bool,
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            branch: String::new(),
            remote_branch: None,
            set_upstream: false,
            force_with_lease: false,
        }
    }
}

/// 一次 remote 调用的运行参数（取消 / 超时 / 轮询粒度）。
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// 取消令牌（复用 task-scheduler 的语义：可克隆、无锁读；触发即 kill
    /// 进程树）。默认是新令牌（未取消）。
    pub cancel: CancelToken,
    /// 整体超时；`None` = 不限时（取消令牌仍是出口）。
    pub timeout: Option<Duration>,
    /// 主循环轮询间隔（取消/超时延迟下限；默认 10ms）。
    pub poll_interval: Duration,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            cancel: CancelToken::new(),
            timeout: None,
            poll_interval: Duration::from_millis(10),
        }
    }
}

// ---------------------------------------------------------------------------
// 凭据：提供者 / 存储 / ASKPASS 桥
// ---------------------------------------------------------------------------

/// git 经 `GIT_ASKPASS` 发起的一次询问。
///
/// `prompt` 是 git 原文（如 `Username for 'https://github.com': `），可直接
/// 展示给用户弹窗；`is_secret` 是启发式（prompt 含 "Password"），仅决定
/// UI 是否回显掩码，本层不依赖它做逻辑分支。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskpassRequest {
    pub prompt: String,
    pub is_secret: bool,
}

/// 凭据提供者：askpass 桥把 git 的询问转到这里（主程序可弹窗，测试可
/// 用 fake）。返回 `None` = 拒答（git 收空串 → 认证失败收尾，不挂起）。
pub trait CredentialProvider: Send + Sync {
    fn answer(&self, request: &AskpassRequest) -> Option<String>;
}

/// 凭据存储失败（后端侧错误；**不含也不应含凭据明文**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStoreError {
    pub backend: String,
}

impl std::fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "credential store backend: {}", self.backend)
    }
}

impl std::error::Error for CredentialStoreError {}

/// OS keychain 存储抽象（存 token / HTTPS 凭据；不落日志）。
pub trait CredentialStore: Send + Sync {
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError>;
    /// 无条目返回 `Ok(None)`。
    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError>;
    /// 条目不存在也视为成功（幂等删除）。
    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError>;
}

/// 进程内内存实现（测试与"本次会话缓存"兜底）。
#[derive(Default)]
pub struct MemoryCredentialStore(Mutex<std::collections::HashMap<(String, String), String>>);

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
        self.0
            .lock()
            .expect("memory credential store mutex poisoned")
            .insert(
                (service.to_string(), account.to_string()),
                secret.to_string(),
            );
        Ok(())
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        Ok(self
            .0
            .lock()
            .expect("memory credential store mutex poisoned")
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError> {
        self.0
            .lock()
            .expect("memory credential store mutex poisoned")
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

/// [`CredentialStore`] 的 OS keychain 实现（keyring crate，精确锁 `=4.2.0`）。
///
/// 平台后端：Windows Credential Manager / macOS Keychain / Linux secret
/// service（keyring 4.2 default `v1` 组合）。所有后端错误转
/// [`CredentialStoreError`]（keyring 的错误串不含密码本体）。
pub struct KeyringCredentialStore;

impl KeyringCredentialStore {
    pub fn new() -> Self {
        Self
    }
}

impl Default for KeyringCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn save(&self, service: &str, account: &str, secret: &str) -> Result<(), CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        entry
            .set_password(secret)
            .map_err(|err| CredentialStoreError {
                backend: err.to_string(),
            })
    }

    fn load(&self, service: &str, account: &str) -> Result<Option<String>, CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(CredentialStoreError {
                backend: err.to_string(),
            }),
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), CredentialStoreError> {
        let entry = keyring::Entry::new(service, account).map_err(|err| CredentialStoreError {
            backend: err.to_string(),
        })?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(CredentialStoreError {
                backend: err.to_string(),
            }),
        }
    }
}

/// askpass 桥：把 [`CredentialProvider`] 回调接到 git 的 `GIT_ASKPASS` 机制。
///
/// 实现：本机临时目录写入一个 POSIX sh 桥脚本（helper 进程，由 git 以
/// `askpass <prompt>` 方式经自身 sh 执行——Git for Windows 与 POSIX git
/// 均如此，见模块文档的实测记录），桥脚本把 prompt 写进 `prompt` 文件并
/// 轮询 `answer` 文件；宿主侧 watcher 线程读 prompt → 调 provider → 原子
/// 写 answer。目录随 Drop 清理。
///
/// # 生产形态
/// 发布版主程序可以自举更快的 helper（app 二进制自带 askpass 模式 +
/// named pipe），本桥是零依赖、可移植、可测试的默认实现；两者共享同一
/// [`CredentialProvider`] 接口。
pub(crate) struct AskpassBridge {
    dir: PathBuf,
    script: PathBuf,
    stop: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl AskpassBridge {
    pub(crate) fn install(provider: Arc<dyn CredentialProvider>) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let seq = ASKPASS_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "bosk-askpass-{}-{}-{}",
            std::process::id(),
            nanos,
            seq
        ));
        std::fs::create_dir_all(&dir)?;
        let script = windows_space_free_path(dir.join("askpass.sh"));
        let body = askpass_script_body(&dir);
        // git 经 sh 执行脚本；LF 行尾是 POSIX sh 的硬要求。
        {
            let mut f = std::fs::File::create(&script)?;
            f.write_all(body.as_bytes())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let watch_dir = dir.clone();
        let watch_stop = stop.clone();
        let watcher = std::thread::Builder::new()
            .name("bosk-askpass-bridge".into())
            .spawn(move || {
                while !watch_stop.load(Ordering::Acquire) {
                    if let Some(prompt) = take_prompt(&watch_dir) {
                        let request = AskpassRequest {
                            is_secret: prompt.contains("Password") || prompt.contains("password"),
                            prompt,
                        };
                        if let Some(answer) = provider.answer(&request) {
                            write_answer(&watch_dir, &answer);
                        } else {
                            // 拒答：写空 answer 让脚本立即返回（git 收空串）。
                            write_answer(&watch_dir, "");
                        }
                        continue;
                    }
                    std::thread::sleep(ASKPASS_POLL_INTERVAL);
                }
            })?;
        Ok(Self {
            dir,
            script,
            stop,
            watcher: Some(watcher),
        })
    }

    /// 交给子进程的 env（`GIT_ASKPASS=<脚本路径>`）。
    pub(crate) fn env_pair(&self) -> (&'static str, String) {
        ("GIT_ASKPASS", self.script.to_string_lossy().into_owned())
    }
}

impl Drop for AskpassBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 读取并删除 prompt 文件（桥脚本 → watcher 的握手侧）。
fn take_prompt(dir: &Path) -> Option<String> {
    let prompt = dir.join("prompt");
    let body = std::fs::read_to_string(&prompt).ok()?;
    let _ = std::fs::remove_file(&prompt);
    let trimmed = body.trim_end_matches(['\n', '\r']).to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// watcher → 桥脚本：先写 tmp 再 rename（sh 侧 `cat` 不会读到半个文件）。
fn write_answer(dir: &Path, answer: &str) {
    let tmp = dir.join("answer.tmp");
    let target = dir.join("answer");
    if std::fs::write(&tmp, format!("{answer}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, &target);
    }
}

/// 生成桥脚本正文（LF 行尾；目录路径中的单引号做 sh 转义）。
fn askpass_script_body(dir: &Path) -> String {
    let d = dir.to_string_lossy().replace('\'', r"'\''");
    format!(
        r#"#!/bin/sh
# bosk GIT_ASKPASS bridge: forward the prompt to the host process via files.
d='{d}'
rm -f "$d/answer" "$d/answer.tmp"
printf '%s' "$1" > "$d/prompt.tmp"
mv -f "$d/prompt.tmp" "$d/prompt"
step=0.05
rounds={ASKPASS_SCRIPT_ROUNDS}
sleep "$step" 2>/dev/null || {{ step=1; rounds=30; }}
i=0
while [ "$i" -lt "$rounds" ]; do
    if [ -f "$d/answer" ]; then
        cat "$d/answer"
        rm -f "$d/answer"
        exit 0
    fi
    sleep "$step"
    i=$((i+1))
done
exit 1
"#
    )
}

/// Windows：GIT_ASKPASS 由 git 经 `sh -c '<argv0> "$@"'` 执行，路径含空格
/// 会破坏这条拼装。脚本目录选在 %TEMP%（通常无空格）；万一用户名带空格，
/// 尝试 8.3 短路径（GetShortPathNameW，与 `crate::proc` 同为 kernel32
/// extern 零依赖）；仍失败则原样返回并在 git 侧以清晰的 spawn/auth 错误
/// 收尾。
#[cfg(windows)]
fn windows_space_free_path(path: PathBuf) -> PathBuf {
    fn short_path(p: &Path) -> Option<PathBuf> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetShortPathNameW(long: *const u16, short: *mut u16, len: u32) -> u32;
        }
        let wide: Vec<u16> = p
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let len = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let written = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), len) };
        if written == 0 || written as usize > buf.len() {
            return None;
        }
        buf.truncate(written as usize);
        Some(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
    }

    let spaced = path.to_string_lossy().chars().any(char::is_whitespace);
    if !spaced {
        return path;
    }
    short_path(&path)
        .filter(|p| !p.to_string_lossy().chars().any(char::is_whitespace))
        .unwrap_or(path)
}

#[cfg(not(windows))]
fn windows_space_free_path(path: PathBuf) -> PathBuf {
    path
}

// ---------------------------------------------------------------------------
// 执行器
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteKind {
    Fetch,
    Pull,
    Push,
}

/// fetch / pull / push 执行器（系统 git CLI 子进程；一个仓库一个实例，
/// 每次调用独立子进程；同仓库串行由上层调度负责，plan §10.4 调度红线）。
pub struct GitRemote {
    repo: PathBuf,
    git_binary: String,
    /// 追加的 `-c k=v` 配置（测试隔离凭据 helper、上层注入仓库级覆盖）。
    extra_config: Vec<(String, String)>,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    /// Windows 解析出的「真 git」二进制（见 `crate::proc::resolve_direct_git`）。
    direct: Option<PathBuf>,
}

impl std::fmt::Debug for GitRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRemote")
            .field("repo", &self.repo)
            .field("git_binary", &self.git_binary)
            .field("extra_config", &self.extra_config)
            .field("credential_provider", &self.credential_provider.is_some())
            .field("direct", &self.direct)
            .finish()
    }
}

impl GitRemote {
    /// 面向 `repo`（工作目录或 .git 均可，git -C 语义）。
    pub fn open(repo: impl AsRef<Path>) -> Self {
        let repo = repo.as_ref().to_path_buf();
        let git_binary = "git".to_string();
        let direct = resolve_direct_git(&git_binary);
        Self {
            repo,
            git_binary,
            extra_config: Vec::new(),
            credential_provider: None,
            direct,
        }
    }

    /// 覆盖 git 可执行入口（默认 PATH 上的 `git`）。
    pub fn with_git_binary(mut self, binary: impl Into<String>) -> Self {
        self.git_binary = binary.into();
        self.direct = resolve_direct_git(&self.git_binary);
        self
    }

    /// 追加 `-c k=v` 配置（先于子命令，多次调用按序生效）。
    pub fn with_extra_config(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_config.push((key.into(), value.into()));
        self
    }

    /// 挂凭据提供者（askpass 桥回调；测试用 fake，生产用弹窗实现）。
    pub fn with_credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }

    /// `git fetch [--prune] <remote> [<refspec>]`。
    pub fn fetch(
        &self,
        opts: FetchOptions,
        run: &RunOptions,
        on_event: &mut dyn FnMut(RemoteEvent),
    ) -> Result<RemoteOutcome, RemoteError> {
        self.run_git_op(plan_fetch_argv(&opts), RemoteKind::Fetch, run, on_event)
    }

    /// `git pull [--ff-only | --rebase [--autostash] | --no-rebase] <remote> [<branch>]`。
    pub fn pull(
        &self,
        opts: PullOptions,
        run: &RunOptions,
        on_event: &mut dyn FnMut(RemoteEvent),
    ) -> Result<RemoteOutcome, RemoteError> {
        self.run_git_op(plan_pull_argv(&opts), RemoteKind::Pull, run, on_event)
    }

    /// `git push [--set-upstream] [--force-with-lease] <remote> <branch[:remote_branch]>`。
    ///
    /// 绝不追加 `--force`；`--force-with-lease` 仅在
    /// [`PushOptions::force_with_lease`] 显式为 true 时出现。
    pub fn push(
        &self,
        opts: PushOptions,
        run: &RunOptions,
        on_event: &mut dyn FnMut(RemoteEvent),
    ) -> Result<RemoteOutcome, RemoteError> {
        self.run_git_op(plan_push_argv(&opts), RemoteKind::Push, run, on_event)
    }

    /// fetch 将执行的 argv（dry-run/日志同构；首元素恒 "git"）。
    pub fn plan_fetch(&self, opts: &FetchOptions) -> Vec<String> {
        let mut argv = vec!["git".to_string()];
        for (k, v) in &self.extra_config {
            argv.push("-c".into());
            argv.push(format!("{k}={v}"));
        }
        argv.extend(plan_fetch_argv(opts));
        argv
    }

    /// pull 将执行的 argv。
    pub fn plan_pull(&self, opts: &PullOptions) -> Vec<String> {
        let mut argv = vec!["git".to_string()];
        for (k, v) in &self.extra_config {
            argv.push("-c".into());
            argv.push(format!("{k}={v}"));
        }
        argv.extend(plan_pull_argv(opts));
        argv
    }

    /// push 将执行的 argv。
    pub fn plan_push(&self, opts: &PushOptions) -> Vec<String> {
        let mut argv = vec!["git".to_string()];
        for (k, v) in &self.extra_config {
            argv.push("-c".into());
            argv.push(format!("{k}={v}"));
        }
        argv.extend(plan_push_argv(opts));
        argv
    }

    fn run_git_op(
        &self,
        argv: Vec<String>,
        kind: RemoteKind,
        run: &RunOptions,
        on_event: &mut dyn FnMut(RemoteEvent),
    ) -> Result<RemoteOutcome, RemoteError> {
        if run.cancel.is_cancelled() {
            return Err(RemoteError::Cancelled);
        }
        // askpass 桥先行安装（Drop 时清理目录/线程）。
        let bridge = match &self.credential_provider {
            Some(provider) => Some(AskpassBridge::install(provider.clone()).map_err(|err| {
                RemoteError::Spawn {
                    message: format!("askpass bridge: {err}"),
                }
            })?),
            None => None,
        };

        let binary = self
            .direct
            .clone()
            .unwrap_or_else(|| PathBuf::from(&self.git_binary));
        let mut cmd = Command::new(&binary);
        for (k, v) in &self.extra_config {
            cmd.arg("-c").arg(format!("{k}={v}"));
        }
        cmd.arg("-C").arg(&self.repo).args(&argv);
        // 非交互红线（plan §6.2 / §8 R5）：
        // - GIT_TERMINAL_PROMPT=0：绝不等待看不见的终端提示；
        // - GIT_EDITOR=:：pull merge 提交信息绝不打开编辑器挂起后台线程
        //   （argv 已带 --no-edit，这里兜底覆盖用户配置）。
        // SSH 认证不接管：继承用户环境走系统 ssh-agent / SSH_ASKPASS。
        let mut envs: Vec<(&'static str, String)> = vec![
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GIT_EDITOR", ":".into()),
        ];
        if let Some(bridge) = &bridge {
            let (k, v) = bridge.env_pair();
            envs.push((k, v));
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, tree) = spawn_contained(&mut cmd).map_err(|err| RemoteError::Spawn {
            message: format!("{}: {err}", binary.display()),
        })?;

        let stdout: ChildStdout = child
            .stdout
            .take()
            .expect("piped stdout was just configured");
        let stderr: ChildStderr = child
            .stderr
            .take()
            .expect("piped stderr was just configured");
        let (tx, rx) = channel::<RemoteEvent>();
        let stdout_text = Arc::new(Mutex::new(String::new()));
        let stderr_text = Arc::new(Mutex::new(String::new()));
        let readers = spawn_reader(stdout, false, tx.clone(), stdout_text.clone())
            .and_then(|h1| spawn_reader(stderr, true, tx, stderr_text.clone()).map(|h2| (h1, h2)));
        let (stdout_reader, stderr_reader) = match readers {
            Ok(pair) => pair,
            Err(err) => {
                // reader 起不来：先杀树回收子进程再报错，不留孤儿。
                tree.kill(&mut child);
                return Err(err);
            }
        };

        let deadline = run.timeout.map(|t| Instant::now() + t);
        enum End {
            Exited(ExitStatus),
            Cancelled,
            Timeout,
        }
        let end = loop {
            match child.try_wait() {
                Ok(Some(status)) => break End::Exited(status),
                Ok(None) => {}
                Err(err) => {
                    // 读不了子进程状态（句柄失效）：按树杀收尾，不留僵尸。
                    tree.kill(&mut child);
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    drain_events(&rx, on_event);
                    return Err(RemoteError::Spawn {
                        message: format!("wait: {err}"),
                    });
                }
            }
            if run.cancel.is_cancelled() {
                break End::Cancelled;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break End::Timeout;
            }
            drain_events(&rx, on_event);
            std::thread::sleep(run.poll_interval);
        };

        match end {
            End::Exited(status) => {
                let _ = child.wait(); // try_wait 已回收；此处幂等兜底
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                drain_events(&rx, on_event);
                let code = status.code();
                let out = capture(&stdout_text);
                let err_text = capture(&stderr_text);
                classify(kind, status.success(), code, &out, &err_text)
            }
            End::Cancelled => {
                tree.kill(&mut child);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                drain_events(&rx, on_event);
                Err(RemoteError::Cancelled)
            }
            End::Timeout => {
                tree.kill(&mut child);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                drain_events(&rx, on_event);
                Err(RemoteError::Timeout {
                    timeout: run.timeout.unwrap_or_default(),
                })
            }
        }
    }
}

/// stderr/stdout reader：按 `\r`/`\n` 切分、解析进度、透传未知行，并把
/// 原文拷进 capture（分类用，带 256KiB 上限）。
fn spawn_reader<R: Read + Send + 'static>(
    mut pipe: R,
    is_stderr: bool,
    tx: Sender<RemoteEvent>,
    capture: Arc<Mutex<String>>,
) -> Result<JoinHandle<()>, RemoteError> {
    std::thread::Builder::new()
        .name(if is_stderr {
            "git-remote-stderr".into()
        } else {
            "git-remote-stdout".into()
        })
        .spawn(move || {
            let mut splitter = LineSplitter::default();
            let mut buf = [0u8; 8 * 1024];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break, // EOF 或管道关闭（kill 后正常路径）
                    Ok(n) => {
                        for line in splitter.feed(&buf[..n]) {
                            emit_line(is_stderr, &line, &tx, &capture);
                        }
                    }
                }
            }
            for line in splitter.finish() {
                emit_line(is_stderr, &line, &tx, &capture);
            }
        })
        .map_err(|err| RemoteError::Spawn {
            message: format!("reader thread: {err}"),
        })
}

fn emit_line(is_stderr: bool, line: &str, tx: &Sender<RemoteEvent>, capture: &Mutex<String>) {
    {
        let mut text = capture.lock().expect("remote capture mutex poisoned");
        if text.len() < CAPTURE_CAP_BYTES {
            let room = CAPTURE_CAP_BYTES - text.len();
            if line.len() < room {
                text.push_str(line);
                text.push('\n');
            } else {
                text.push_str("\n…(truncated)");
            }
        }
    }
    let event = if is_stderr {
        parse_progress_line(line)
            .map_or_else(|| RemoteEvent::Log(line.to_string()), RemoteEvent::Progress)
    } else {
        RemoteEvent::Log(line.to_string())
    };
    // 接收端提前放弃时发送失败——reader 静默收尾（主循环已不在收事件）。
    let _ = tx.send(event);
}

/// 非阻塞收取已就绪事件并回调（等待循环里每轮调用）。
fn drain_events(rx: &Receiver<RemoteEvent>, on_event: &mut dyn FnMut(RemoteEvent)) {
    while let Ok(event) = rx.try_recv() {
        on_event(event);
    }
}

fn capture(text: &Arc<Mutex<String>>) -> String {
    std::mem::take(&mut *text.lock().expect("remote capture mutex poisoned"))
}

/// `\r`/`\n` 行切分器（字节流 → 完整行；块边界安全）。
#[derive(Default)]
struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &b in chunk {
            if b == b'\n' || b == b'\r' {
                if !self.pending.is_empty() {
                    lines.push(String::from_utf8_lossy(&self.pending).into_owned());
                    self.pending.clear();
                }
            } else {
                self.pending.push(b);
            }
        }
        lines
    }

    fn finish(&mut self) -> Vec<String> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        vec![String::from_utf8_lossy(&self.pending).into_owned()]
    }
}

// ---------------------------------------------------------------------------
// 分类
// ---------------------------------------------------------------------------

const AUTH_FAILURE_MARKERS: [&str; 7] = [
    "fatal: Authentication failed",
    "could not read Username",
    "could not read Password",
    "terminal prompts disabled",
    "Permission denied (publickey",
    "The requested URL returned error: 401",
    "error: 401",
];

const CONFLICT_MARKERS: [&str; 2] = ["CONFLICT ", "Automatic merge failed"];

const REJECTED_MARKERS: [&str; 3] = [
    "! [rejected]",
    "failed to push some refs",
    "Not possible to fast-forward",
];

/// 退出码 + 输出 → [`RemoteOutcome`]（消息先脱敏）。
///
/// 失败侧按 auth → conflict → rejected 顺序匹配（三者互斥时 auth 优先：
/// 先网络后语义）。成功侧按命令各自的摘要行判定。
pub(crate) fn classify(
    kind: RemoteKind,
    success: bool,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<RemoteOutcome, RemoteError> {
    let combined = redact_url_credentials(&format!("{stdout}\n{stderr}"));
    if !success {
        if AUTH_FAILURE_MARKERS.iter().any(|m| combined.contains(m)) {
            return Ok(RemoteOutcome::AuthFailed {
                message: concise_message(&combined),
            });
        }
        if CONFLICT_MARKERS.iter().any(|m| combined.contains(m)) {
            return Ok(RemoteOutcome::Conflict {
                message: concise_message(&combined),
            });
        }
        if REJECTED_MARKERS.iter().any(|m| combined.contains(m)) {
            return Ok(RemoteOutcome::Rejected {
                message: concise_message(&combined),
            });
        }
        return Err(RemoteError::Git {
            exit_code,
            message: concise_message(&combined),
        });
    }
    Ok(match kind {
        RemoteKind::Fetch => {
            if fetch_had_updates(stderr) {
                RemoteOutcome::Fetched
            } else {
                RemoteOutcome::UpToDate
            }
        }
        RemoteKind::Pull => {
            if combined.contains("Successfully rebased") {
                RemoteOutcome::Rebased
            } else if combined.contains("Merge made by") {
                RemoteOutcome::Merged
            } else if combined.contains("Fast-forward") {
                RemoteOutcome::FastForward
            } else if combined.contains("Already up to date")
                || combined.contains("Already up-to-date")
            {
                RemoteOutcome::UpToDate
            } else {
                // pull 内部一定先 fetch；识别不出合入形态时按"取回了更新"收。
                RemoteOutcome::Fetched
            }
        }
        RemoteKind::Push => {
            if combined.contains("Everything up-to-date") {
                RemoteOutcome::UpToDate
            } else {
                RemoteOutcome::Pushed
            }
        }
    })
}

/// fetch stderr 是否带 ref 更新行（[new branch]/[new tag]/[deleted] 或
/// `old..new  ref -> ref` / 强制更新 `old...new`）。
fn fetch_had_updates(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains("[new branch]")
            || line.contains("[new tag]")
            || line.contains("[new ref]")
            || line.contains("[deleted]")
            || (line.contains("..") && line.contains("->"))
    })
}

/// 取最有信息量的一行：CONFLICT > ! [rejected]/ff-only > fatal:/error: >
/// 首条非空行；截到 ~300 字符。
fn concise_message(combined: &str) -> String {
    let mut fallback = "";
    let mut fatal = "";
    let mut conflict = "";
    let mut rejected = "";
    for line in combined.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if fallback.is_empty() {
            fallback = line;
        }
        if conflict.is_empty() && line.contains("CONFLICT") {
            conflict = line;
        }
        if rejected.is_empty()
            && (line.contains("! [rejected]") || line.contains("Not possible to fast-forward"))
        {
            rejected = line;
        }
        if fatal.is_empty() && (line.starts_with("fatal:") || line.starts_with("error:")) {
            fatal = line;
        }
    }
    let mut message = if !conflict.is_empty() {
        conflict.to_string()
    } else if !rejected.is_empty() {
        rejected.to_string()
    } else if !fatal.is_empty() {
        fatal.to_string()
    } else {
        fallback.to_string()
    };
    if message.chars().count() > 300 {
        message = message.chars().take(300).collect();
        message.push('…');
    }
    message
}

// ---------------------------------------------------------------------------
// argv 计划（dry-run 同构；纯函数，不触碰文件系统）
// ---------------------------------------------------------------------------

fn plan_fetch_argv(opts: &FetchOptions) -> Vec<String> {
    let mut argv = vec!["fetch".into(), "--progress".into()];
    if opts.prune {
        argv.push("--prune".into());
    }
    if opts.all_remotes {
        argv.push("--all".into());
    } else {
        argv.push(opts.remote.clone());
        if let Some(refspec) = &opts.refspec {
            argv.push(refspec.clone());
        }
    }
    argv
}

fn plan_pull_argv(opts: &PullOptions) -> Vec<String> {
    let mut argv = vec!["pull".into(), "--progress".into(), "--no-edit".into()];
    match opts.strategy {
        PullStrategy::FfOnly => argv.push("--ff-only".into()),
        PullStrategy::Rebase => {
            argv.push("--rebase".into());
            if opts.autostash {
                argv.push("--autostash".into());
            }
        }
        PullStrategy::Merge => argv.push("--no-rebase".into()),
    }
    argv.push(opts.remote.clone());
    if let Some(branch) = &opts.branch {
        argv.push(branch.clone());
    }
    argv
}

fn plan_push_argv(opts: &PushOptions) -> Vec<String> {
    let mut argv = vec!["push".into(), "--progress".into()];
    if opts.set_upstream {
        argv.push("--set-upstream".into());
    }
    if opts.force_with_lease {
        argv.push("--force-with-lease".into());
    }
    argv.push(opts.remote.clone());
    match &opts.remote_branch {
        Some(remote_branch) => argv.push(format!("{}:{}", opts.branch, remote_branch)),
        None => argv.push(opts.branch.clone()),
    }
    argv
}

// ---------------------------------------------------------------------------
// 单元测试（解析 / 分类 / 计划 / 脱敏 / 存储；端到端在 tests/remote_e2e.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ----- 进度解析（含 \r 覆盖场景） -----

    #[test]
    fn progress_parses_counting_receiving_writing_lines() {
        let e = parse_progress_line("Counting objects: 100% (5/5), done.").unwrap();
        assert_eq!(e.phase, ProgressPhase::Counting);
        assert_eq!((e.done, e.total, e.percent), (Some(5), Some(5), Some(100)));
        assert!(e.finished);
        assert_eq!(e.raw, "Counting objects: 100% (5/5), done.");

        let e = parse_progress_line("Receiving objects:  23% (34/148), 12.34 KiB | 456.00 KiB/s")
            .unwrap();
        assert_eq!(e.phase, ProgressPhase::Receiving);
        assert_eq!(
            (e.done, e.total, e.percent),
            (Some(34), Some(148), Some(23))
        );
        assert!(!e.finished);
        assert_eq!(e.throughput.as_deref(), Some("456.00 KiB/s"));

        let e = parse_progress_line("Writing objects: 100% (3/3), 253 bytes | 253.00 KiB/s, done.")
            .unwrap();
        assert_eq!(e.phase, ProgressPhase::Writing);
        assert!(e.finished);
        assert_eq!(e.throughput.as_deref(), Some("253.00 KiB/s"));

        let e = parse_progress_line("Enumerating objects: 12, done.").unwrap();
        assert_eq!(e.phase, ProgressPhase::Enumerating);
        assert_eq!(e.done, Some(12));
        assert_eq!(e.total, None);
        assert_eq!(e.percent, None);

        let e =
            parse_progress_line("Total 3 (delta 1), reused 2 (delta 0), pack-reused 0").unwrap();
        assert_eq!(e.phase, ProgressPhase::Total);
        assert_eq!(e.done, Some(3));

        let e = parse_progress_line("Updating files: 100% (2/2), done.").unwrap();
        assert_eq!(e.phase, ProgressPhase::Updating);
        assert!(e.finished);

        let e = parse_progress_line("Resolving deltas:  40% (2/5)").unwrap();
        assert_eq!(e.phase, ProgressPhase::Resolving);
        assert_eq!((e.done, e.total, e.percent), (Some(2), Some(5), Some(40)));
        assert!(!e.finished);
    }

    #[test]
    fn progress_parses_remote_prefixed_lines_keeping_raw() {
        let e = parse_progress_line("remote: Counting objects: 100% (12/12), done.").unwrap();
        assert_eq!(e.phase, ProgressPhase::Counting);
        assert_eq!(e.raw, "remote: Counting objects: 100% (12/12), done.");
    }

    #[test]
    fn progress_unknown_lines_return_none() {
        assert!(parse_progress_line("").is_none());
        assert!(parse_progress_line("From https://example.com/repo").is_none());
        assert!(parse_progress_line(" * [new branch]      main       -> origin/main").is_none());
        assert!(parse_progress_line("POST git-upload-pack (gzip 1234 to 567 bytes)").is_none());
    }

    #[test]
    fn splitter_handles_cr_and_lf_and_chunk_boundaries() {
        let mut s = LineSplitter::default();
        let mut lines = Vec::new();
        // 模拟真实 stderr：\r 重写 + \n 收尾 + 跨块切分。
        lines.extend(s.feed(b"Receiving objects:  10% (1/10)\rReceiving objects: 100% (10/10)"));
        lines.extend(s.feed(b", done.\nUnpacking objects: 100% (2/2), done."));
        lines.extend(s.feed(b"\r\n"));
        lines.extend(s.finish());
        assert_eq!(
            lines,
            vec![
                "Receiving objects:  10% (1/10)",
                "Receiving objects: 100% (10/10), done.",
                "Unpacking objects: 100% (2/2), done.",
            ]
        );
        let events: Vec<_> = lines
            .iter()
            .filter_map(|l| parse_progress_line(l))
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].percent, Some(10));
        assert!(events[1].finished);
    }

    // ----- 分类 -----

    #[test]
    fn classify_fetch_up_to_date_and_fetched() {
        assert_eq!(
            classify(RemoteKind::Fetch, true, Some(0), "", "").unwrap(),
            RemoteOutcome::UpToDate
        );
        let stderr = "From file:///tmp/x\n * [new branch]      main       -> origin/main\n";
        assert_eq!(
            classify(RemoteKind::Fetch, true, Some(0), "", stderr).unwrap(),
            RemoteOutcome::Fetched
        );
        let stderr = "From file:///tmp/x\n   abc1234..def5678  main       -> origin/main\n";
        assert_eq!(
            classify(RemoteKind::Fetch, true, Some(0), "", stderr).unwrap(),
            RemoteOutcome::Fetched
        );
    }

    #[test]
    fn classify_pull_strategies_and_conflict() {
        let cases = [
            ("Already up to date.", RemoteOutcome::UpToDate),
            (
                "\nFast-forward\n  a.txt | 1 +\n",
                RemoteOutcome::FastForward,
            ),
            ("Merge made by the 'ort' strategy.", RemoteOutcome::Merged),
            (
                "Successfully rebased and updated refs/heads/main.",
                RemoteOutcome::Rebased,
            ),
        ];
        for (text, want) in cases {
            assert_eq!(
                classify(RemoteKind::Pull, true, Some(0), text, "").unwrap(),
                want,
                "{text}"
            );
        }
        let conflict = stdout_of_conflict();
        assert!(matches!(
            classify(RemoteKind::Pull, false, Some(1), &conflict, ""),
            Ok(RemoteOutcome::Conflict { .. })
        ));
    }

    fn stdout_of_conflict() -> String {
        "Auto-merging a.txt\nCONFLICT (content): Merge conflict in a.txt\nAutomatic merge failed; fix conflicts and then commit the result.\n".into()
    }

    #[test]
    fn classify_push_up_to_date_pushed_rejected() {
        assert_eq!(
            classify(
                RemoteKind::Push,
                true,
                Some(0),
                "Everything up-to-date\n",
                ""
            )
            .unwrap(),
            RemoteOutcome::UpToDate
        );
        assert_eq!(
            classify(
                RemoteKind::Push,
                true,
                Some(0),
                "To file:///tmp/x\n   abc..def  main -> main\n",
                ""
            )
            .unwrap(),
            RemoteOutcome::Pushed
        );
        let rejected = "To file:///tmp/x\n ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to 'file:///tmp/x'\n";
        assert!(matches!(
            classify(RemoteKind::Push, false, Some(1), rejected, ""),
            Ok(RemoteOutcome::Rejected { .. })
        ));
    }

    #[test]
    fn classify_auth_failure_and_terminal_prompt_disabled() {
        let texts = [
            "fatal: Authentication failed for 'https://example.com/repo/'",
            "fatal: could not read Username for 'http://127.0.0.1:51612/': terminal prompts disabled",
            "user@host: Permission denied (publickey).\r\nfatal: Could not read from remote repository.",
        ];
        for text in texts {
            assert!(matches!(
                classify(RemoteKind::Fetch, false, Some(128), "", text),
                Ok(RemoteOutcome::AuthFailed { .. })
            ));
        }
    }

    #[test]
    fn classify_unrecognized_failure_is_git_error() {
        assert!(matches!(
            classify(
                RemoteKind::Fetch,
                false,
                Some(128),
                "",
                "fatal: bad object refs/heads/x"
            ),
            Err(RemoteError::Git {
                exit_code: Some(128),
                ..
            })
        ));
    }

    // ----- 脱敏 -----

    #[test]
    fn redact_url_credentials_masks_userinfo_and_keeps_plain_urls() {
        assert_eq!(
            redact_url_credentials(
                "fatal: could not read Username for 'https://user:s3cr3t@example.com/repo': x"
            ),
            "fatal: could not read Username for 'https://***@example.com/repo': x"
        );
        assert_eq!(
            redact_url_credentials("ssh://deploy:pem@host:2222/path"),
            "ssh://***@host:2222/path"
        );
        // 无 userinfo 的 URL 原样保留；@ 在路径里（如 email）不受影响。
        assert_eq!(
            redact_url_credentials("https://example.com/a?b=1#c"),
            "https://example.com/a?b=1#c"
        );
        assert_eq!(
            redact_url_credentials("Author: a@b.com in body"),
            "Author: a@b.com in body"
        );
        // 多个 URL 各自脱敏。
        let two = "https://u1:p1@a.com/x https://u2:p2@b.com/y";
        assert_eq!(
            redact_url_credentials(two),
            "https://***@a.com/x https://***@b.com/y"
        );
    }

    #[test]
    fn classify_messages_are_redacted() {
        let text = "fatal: could not read Username for 'https://user:hunter2@example.com/repo': terminal prompts disabled";
        let out = classify(RemoteKind::Fetch, false, Some(128), "", text).unwrap();
        match out {
            RemoteOutcome::AuthFailed { message } => {
                assert!(!message.contains("hunter2"));
                assert!(!message.contains("user:"));
                assert!(message.contains("***@example.com"));
            }
            other => panic!("want AuthFailed, got {other:?}"),
        }
    }

    // ----- argv 计划 -----

    #[test]
    fn plan_argv_matches_contract_and_never_contains_force() {
        let r = GitRemote::open("/tmp/repo").with_extra_config("credential.helper", "");
        let argv = r.plan_fetch(&FetchOptions {
            prune: true,
            ..FetchOptions::default()
        });
        assert_eq!(
            argv,
            [
                "git",
                "-c",
                "credential.helper=",
                "fetch",
                "--progress",
                "--prune",
                "origin"
            ]
        );

        let argv = r.plan_fetch(&FetchOptions {
            prune: true,
            all_remotes: true,
            remote: "ignored".into(),
            refspec: Some("ignored".into()),
        });
        assert_eq!(
            argv,
            [
                "git",
                "-c",
                "credential.helper=",
                "fetch",
                "--progress",
                "--prune",
                "--all"
            ]
        );

        let argv = r.plan_fetch(&FetchOptions {
            all_remotes: true,
            ..FetchOptions::default()
        });
        assert_eq!(
            argv,
            [
                "git",
                "-c",
                "credential.helper=",
                "fetch",
                "--progress",
                "--all"
            ]
        );

        let argv = r.plan_pull(&PullOptions {
            strategy: PullStrategy::Rebase,
            autostash: true,
            branch: Some("main".into()),
            ..PullOptions::default()
        });
        assert_eq!(
            argv,
            [
                "git",
                "-c",
                "credential.helper=",
                "pull",
                "--progress",
                "--no-edit",
                "--rebase",
                "--autostash",
                "origin",
                "main"
            ]
        );

        let argv = r.plan_pull(&PullOptions::default());
        assert!(argv.contains(&"--ff-only".to_string()));
        assert!(!argv.contains(&"--autostash".to_string()));

        let argv = r.plan_pull(&PullOptions {
            strategy: PullStrategy::Merge,
            ..PullOptions::default()
        });
        assert!(argv.contains(&"--no-rebase".to_string()));

        let argv = r.plan_push(&PushOptions {
            branch: "feature".into(),
            set_upstream: true,
            force_with_lease: true,
            ..PushOptions::default()
        });
        assert_eq!(
            argv,
            [
                "git",
                "-c",
                "credential.helper=",
                "push",
                "--progress",
                "--set-upstream",
                "--force-with-lease",
                "origin",
                "feature"
            ]
        );
        assert!(!argv.contains(&"--force".to_string()));

        let argv = r.plan_push(&PushOptions {
            branch: "main".into(),
            remote_branch: Some("trunk".into()),
            ..PushOptions::default()
        });
        assert_eq!(argv.last().map(String::as_str), Some("main:trunk"));
        assert!(!argv.contains(&"--force-with-lease".to_string()));
    }

    // ----- 凭据存储（内存实现） -----

    #[test]
    fn memory_store_roundtrip_and_idempotent_delete() {
        let store = MemoryCredentialStore::new();
        assert_eq!(store.load("svc", "acc").unwrap(), None);
        store.save("svc", "acc", "s3cr3t").unwrap();
        assert_eq!(store.load("svc", "acc").unwrap().as_deref(), Some("s3cr3t"));
        store.delete("svc", "acc").unwrap();
        store.delete("svc", "acc").unwrap(); // 幂等
        assert_eq!(store.load("svc", "acc").unwrap(), None);
    }

    // ----- askpass 桥（脚本形态；完整流程走 e2e） -----

    #[test]
    fn askpass_script_is_lf_and_has_handshake_protocol() {
        let body = askpass_script_body(Path::new("/tmp/bosk-askpass-x"));
        assert!(body.starts_with("#!/bin/sh\n"));
        assert!(!body.contains('\r'), "script must use LF endings");
        assert!(body.contains("rm -f \"$d/answer\""));
        assert!(body.contains("printf '%s' \"$1\" > \"$d/prompt.tmp\""));
        assert!(body.contains("cat \"$d/answer\""));
        assert!(body.contains("exit 1"));
        // 目录里的单引号被转义，不破坏脚本。
        let body = askpass_script_body(Path::new("/tmp/it's"));
        assert!(body.contains(r"'\''"));
    }

    #[test]
    fn askpass_request_secret_heuristic() {
        let make = |p: &str| AskpassRequest {
            prompt: p.to_string(),
            is_secret: p.contains("Password") || p.contains("password"),
        };
        assert!(!make("Username for 'https://github.com': ").is_secret);
        assert!(make("Password for 'https://user@github.com': ").is_secret);
    }

    #[test]
    fn outcome_kind_labels_are_stable() {
        assert_eq!(RemoteOutcome::UpToDate.kind(), "up-to-date");
        assert_eq!(RemoteOutcome::Rebased.kind(), "rebased");
        assert_eq!(
            RemoteOutcome::AuthFailed {
                message: String::new()
            }
            .kind(),
            "auth-failed"
        );
        assert!(RemoteOutcome::Pushed.is_success());
        assert!(
            !RemoteOutcome::Rejected {
                message: String::new()
            }
            .is_success()
        );
    }
}
