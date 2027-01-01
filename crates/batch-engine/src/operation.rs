//! 批量操作枚举与精确 git 命令计划（dry-run 同构）。
//!
//! `Operation::plan()` 返回的命令 argv 与实际执行路径使用同一组静态参数：
//! fetch/pull/push 经 `git_engine::remote::GitRemote` 执行，status/stash 等
//! 本地命令经 [`crate::local`] 执行。引擎把仓库路径作为 `git -C <repo>`
//! 上下文传入；dry-run 报告把每条命令与仓库路径配对列出。

use std::fmt;

/// 拉取策略（与 `git_engine::remote::PullStrategy` 同一类型，避免两套映射）。
pub use git_engine::remote::PullStrategy;

/// 默认远端名。
pub const DEFAULT_REMOTE: &str = "origin";
/// push 的 refspec：`HEAD` 会被 git 解析为当前分支并推到同名远端分支。
pub const PUSH_REFSPEC: &str = "HEAD";
/// 批量自动 stash（预检脏工作区 + AutoStash 策略）使用的命名。
pub const AUTOSTASH_MESSAGE: &str = "bosk-batch-autostash";
/// 用户显式 Stash 操作使用的命名。
pub const STASH_MESSAGE: &str = "bosk-batch-stash";
/// Quick Sync 命名 stash 消息前缀（`autobak:<时间戳>`）。
pub const SYNC_STASH_MESSAGE_PREFIX: &str = "autobak:";
/// `Operation::Sync.plan()` 中的 stash 消息模板；执行时替换为
/// `autobak:<Unix 毫秒时间戳>`。
pub const SYNC_STASH_MESSAGE_TEMPLATE: &str = "autobak:<timestamp>";

/// `git status` 参数（预检与 Status 操作共用；只读，不修改工作区）。
pub(crate) const STATUS_ARGS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "--branch",
    "--untracked-files=normal",
];
/// `git stash push` 参数（Stash 操作；包含未跟踪文件，不删除任何文件）。
pub(crate) const STASH_ARGS: &[&str] = &[
    "stash",
    "push",
    "--include-untracked",
    "--message",
    STASH_MESSAGE,
];
/// AutoStash 预检策略的前置命令参数。
pub(crate) const AUTOSTASH_PUSH_ARGS: &[&str] = &[
    "stash",
    "push",
    "--include-untracked",
    "--message",
    AUTOSTASH_MESSAGE,
];
/// AutoStash 预检策略的恢复命令参数（成功 pull 后执行）。
pub(crate) const AUTOSTASH_POP_ARGS: &[&str] = &["stash", "pop"];

/// 一条 git 命令的精确 argv（首元素恒为 `git`）。
///
/// 引擎执行时还会附加 `-C <repo>` 工作目录上下文（与 `GitRemote` 一致），
/// dry-run 报告的每一行把 argv 与该仓库路径一起展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommand {
    /// 完整 argv（含可执行名 `git`）。
    pub argv: Vec<String>,
}

impl GitCommand {
    /// 由参数序列构造（自动在头部补 `git`）。
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut argv = vec!["git".to_string()];
        argv.extend(args.into_iter().map(Into::into));
        Self { argv }
    }

    /// 直接由完整 argv（含 `git`）构造。
    pub fn from_argv(argv: Vec<String>) -> Self {
        Self { argv }
    }

    /// 在 `git` 与子命令之间插入 `-c key=value`（与 `GitRemote::plan_*` 同序）。
    pub(crate) fn with_extra_config(mut self, extra_config: &[(String, String)]) -> Self {
        if extra_config.is_empty() {
            return self;
        }
        let mut argv = Vec::with_capacity(self.argv.len() + extra_config.len() * 2);
        let mut iter = self.argv.into_iter();
        if let Some(git) = iter.next() {
            argv.push(git);
        }
        for (key, value) in extra_config {
            argv.push("-c".to_string());
            argv.push(format!("{key}={value}"));
        }
        argv.extend(iter);
        self.argv = argv;
        self
    }

    /// 面向日志/dry-run 的可读命令行（含必要引号）。
    pub fn shell_display(&self) -> String {
        self.argv
            .iter()
            .map(|arg| quote_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl fmt::Display for GitCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shell_display())
    }
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@%+=,{}".contains(c))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// 批量操作种类（docs/plan.md §10.4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// `git fetch --progress origin`（不 prune，不删除任何 ref）。
    Fetch,
    /// `git pull`，三种策略之一（ff-only / rebase / merge）。
    Pull {
        /// 拉取策略。
        strategy: PullStrategy,
    },
    /// `git push`；`--force-with-lease` 仅在显式 `true` 时出现。
    Push {
        /// 是否显式允许 `--force-with-lease`（默认 false，绝无隐式开启路径）。
        force_with_lease: bool,
    },
    /// Quick Sync（§10.5）：命名 stash → pull --rebase → 按需 push → stash pop。
    Sync,
    /// `git status --porcelain=v2` 只读状态采集。
    Status,
    /// `git stash push --include-untracked`（保留改动，不删除）。
    Stash,
}

impl Operation {
    /// 构造不启用 force 的 Push。
    pub fn push() -> Self {
        Self::Push {
            force_with_lease: false,
        }
    }

    /// 构造显式启用 `--force-with-lease` 的 Push（仅用于显式开启的仓库）。
    pub fn push_force_with_lease() -> Self {
        Self::Push {
            force_with_lease: true,
        }
    }

    /// 构造 Pull。
    pub fn pull(strategy: PullStrategy) -> Self {
        Self::Pull { strategy }
    }

    /// 该操作是否为占位（Sync 已由 #52 落地，当前无占位操作）。
    pub fn is_placeholder(&self) -> bool {
        false
    }

    /// 返回该操作将执行的精确命令序列（dry-run）。
    ///
    /// - `Fetch`：`git fetch --progress origin`（无 `--prune`）；
    /// - `Pull`：`git pull --progress --no-edit <--ff-only|--rebase|--no-rebase> origin`；
    /// - `Push`：`git push --progress [--force-with-lease] origin HEAD`；
    /// - `Status`：`git status --porcelain=v2 --branch --untracked-files=normal`；
    /// - `Stash`：`git stash push --include-untracked --message bosk-batch-stash`；
    /// - `Sync`：命名 stash push `-u -m "autobak:<timestamp>"` →
    ///   `git pull --progress --no-edit --rebase origin` →
    ///   `git push --progress origin HEAD`（仅本地领先时，绝不 force）→
    ///   `git stash pop`（rebase 冲突时保留 stash；push 被拒重试路径见 [`crate::sync`]）。
    pub fn plan(&self) -> Vec<GitCommand> {
        match self {
            Self::Fetch => vec![GitCommand::new(["fetch", "--progress", DEFAULT_REMOTE])],
            Self::Pull { strategy } => {
                let mut args = vec!["pull", "--progress", "--no-edit"];
                match strategy {
                    PullStrategy::FfOnly => args.push("--ff-only"),
                    PullStrategy::Rebase => args.push("--rebase"),
                    PullStrategy::Merge => args.push("--no-rebase"),
                }
                args.push(DEFAULT_REMOTE);
                vec![GitCommand::new(args)]
            }
            Self::Push { force_with_lease } => {
                let mut args = vec!["push", "--progress"];
                if *force_with_lease {
                    args.push("--force-with-lease");
                }
                args.push(DEFAULT_REMOTE);
                args.push(PUSH_REFSPEC);
                vec![GitCommand::new(args)]
            }
            Self::Sync => sync_plan_with_message(SYNC_STASH_MESSAGE_TEMPLATE),
            Self::Status => vec![GitCommand::new(STATUS_ARGS.iter().copied())],
            Self::Stash => vec![GitCommand::new(STASH_ARGS.iter().copied())],
        }
    }
}

/// Quick Sync 的精确命令序列模板（执行时把 `<timestamp>` 替换为实际时间戳）。
pub(crate) fn sync_plan_with_message(message: &str) -> Vec<GitCommand> {
    vec![
        GitCommand::new(["stash", "push", "-u", "-m", message]),
        GitCommand::new([
            "pull",
            "--progress",
            "--no-edit",
            "--rebase",
            DEFAULT_REMOTE,
        ]),
        GitCommand::new(["push", "--progress", DEFAULT_REMOTE, PUSH_REFSPEC]),
        GitCommand::new(["stash", "pop"]),
    ]
}

impl fmt::Display for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fetch => f.write_str("Fetch"),
            Self::Pull {
                strategy: PullStrategy::FfOnly,
            } => f.write_str("Pull(ff-only)"),
            Self::Pull {
                strategy: PullStrategy::Rebase,
            } => f.write_str("Pull(rebase)"),
            Self::Pull {
                strategy: PullStrategy::Merge,
            } => f.write_str("Pull(merge)"),
            Self::Push {
                force_with_lease: false,
            } => f.write_str("Push"),
            Self::Push {
                force_with_lease: true,
            } => f.write_str("Push(force-with-lease)"),
            Self::Sync => f.write_str("Sync"),
            Self::Status => f.write_str("Status"),
            Self::Stash => f.write_str("Stash"),
        }
    }
}

/// `plan` 的自由函数形式，等价于 `operation.plan()`。
pub fn plan(operation: &Operation) -> Vec<GitCommand> {
    operation.plan()
}

/// 引擎配置了额外 `-c k=v` 时，每条命令必须与实际执行同序。
pub(crate) fn plan_with_config(
    operation: &Operation,
    extra_config: &[(String, String)],
) -> Vec<GitCommand> {
    operation
        .plan()
        .into_iter()
        .map(|command| command.with_extra_config(extra_config))
        .collect()
}

/// AutoStash 预检策略的完整命令序列（stash push → 原操作 → stash pop）。
pub(crate) fn autostash_plan(
    operation: &Operation,
    extra_config: &[(String, String)],
) -> Vec<GitCommand> {
    let mut commands = Vec::new();
    commands
        .push(GitCommand::new(AUTOSTASH_PUSH_ARGS.iter().copied()).with_extra_config(extra_config));
    commands.extend(plan_with_config(operation, extra_config));
    commands
        .push(GitCommand::new(AUTOSTASH_POP_ARGS.iter().copied()).with_extra_config(extra_config));
    commands
}
