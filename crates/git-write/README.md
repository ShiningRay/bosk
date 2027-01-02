# git-write — Bosk 暂存 / 取消暂存、提交 / Amend、分支管理、merge / rebase、stash / tag、reflog 与签名写路径执行器（#24 / #25 / #26 / #28 / #30 / #69 / #112 核心部分 + #31 写操作安全）

对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」、§10.15、GitHub issue #24、
issue #25、issue #26、issue #28、issue #30（reflog 核心部分）、issue #69（核心部分）、
issue #112（Stage/Unstage 核心部分）与 issue #31（写操作安全）的 crate。
只做写路径执行器：提交面板、Status 面板每行/分组暂存与取消暂存、
分支菜单、交互式 rebase 拖拽排序与 stash/tag 列表/详情视图 UI 拆为后续独立
issue；本 crate 不改 `crates/git-engine`、`crates/ui-workbench`、`crates/github`、
根 `Cargo.toml`、`docs/`、`LICENSE`。

依赖：仅 workspace 内 `git-engine`、`conflict` 与 `signing`（均为 path），**零新增第三方依赖**。
全部写操作走系统 `git` CLI 子进程、argv 数组传参，绝不拼 shell 字符串。

## 能力与 API

### 提交 / Amend（issue #24）

| 能力 | API |
|---|---|
| 构造引擎（绑定仓库；可指定临时目录） | `GitCliWriteEngine::new(repo)` / `.with_temp_dir(dir)` |
| 普通提交 / amend / `--allow-empty` | `GitCliWriteEngine::commit(CommitRequest)` → `CommitOutcome { oid, final_message }` |
| 精确 argv（供日志 / dry-run / 测试） | `GitCliWriteEngine::commit_argv(message_file, amend, allow_empty)` |
| 带签名覆盖的精确 argv | `GitCliWriteEngine::commit_argv_with_sign(message_file, amend, allow_empty, sign)` |
| 失败保留原稿 | `CommitError::Rejected { hook_output, draft }` / `CommitError::SigningFailed { kind, error, draft }` / `CommitError::Failed { error, draft }` |
| 映射到 `WriteErrorKind` | `impl From<CommitError> for WriteError`、`CommitError::kind() / draft() / hook_output() / to_write_error()` |

`CommitRequest` 字段：`message`（原稿）、`amend`、`allow_empty`、`sign: Option<bool>`
（`None` 遵循 git 配置；`Some(true)` → `-S`；`Some(false)` → `--no-gpg-sign`；
链式构造 `.with_sign(...)`）。自定义 author 留给后续 issue。

### 提交 / 标签签名（issue #69 核心）

- **提交签名**：`CommitRequest::sign` 在 `commit` 子命令之后插入
  `signing::commit_sign_args(sign)`（`-S` / `--no-gpg-sign` / 无参数）；`-F <file>`
  传参不变，钩子语义不变。`WriteOp::Commit` 没有单次签名覆盖字段（`git-engine`
  不在本任务范围），`plan()`/`run()` 保持无签名参数，遵循 `commit.gpgsign` 配置。
- **签名失败**：git 因 gpg/ssh-keygen 缺失、未设 `user.signingkey`、key 过期/不可用、
  pinentry 取消等导致签名失败时返回 `CommitError::SigningFailed { kind, error, draft }`，
  保留用户原稿；`kind: signing::SigningFailureKind` 分类为
  `ToolMissing`（gpg/ssh-keygen 无法启动）/ `NoSigningKey` / `KeyExpired` /
  `PinentryCancelled` / `Other`。映射到 `WriteErrorKind`：`ToolMissing → Spawn`、
  `NoSigningKey`/`KeyExpired → Precondition`、其余 → `Other`；`WriteError.context =
  "commit signing"`，消息含修复提示与 `no unsigned fallback is attempted`。
  **绝不自动降级为未签名提交**（真实 git 临时仓库测试断言 HEAD 不存在/不变、暂存内容
  保留、无未签名提交）。
- **显式覆盖**：`Some(false)` 在 `commit.gpgsign=true` 且 `gpg.program` 指向不存在程序
  时仍成功创建未签名提交（`%G? = N`）；`Some(true)` 在 `commit.gpgsign=false` 时仍强制
  签名（真实 SSH 签名测试断言 `%G? = G` 且 `git verify-commit` Good）。
- **标签签名**：`CreateTagRequest` 增加 `sign: bool` 与 `.with_sign(true)`；
  `with_sign(true)` 必须同时 `annotate = true` 且有非空消息，否则 spawn 前返回
  `TagError::SignedTagRequiresAnnotation`（`Precondition`）。签名附注 tag argv 为
  `git -C <repo> tag -s <name> -m <msg> [<target>]`（`-s` 取代 `-a`，不传 `-u`）；
  签名失败返回 `TagError::SigningFailed { kind, name, error }`（`WriteError.context =
  "tag signing"`），不创建未签名 tag。`WriteOp::Tag` 与显式 API 都经 `git tag`
  遵循 `tag.gpgsign` 配置（注意 git 在 `tag.gpgsign=true` 时会对附注 tag 自动签名，
  且裸轻量 `git tag <name>` 会因缺少 tag 消息失败；本 crate 不额外传 `--no-sign`）。
- **密钥发现 / git config / 本地验证**：在 `crates/signing`（GPG/SSH key 发现、
  allowed_signers 幂等维护、git config 计划/应用、`%G?` 与 `git verify-commit` /
  `verify-tag` 解析）；本 crate 只做写路径签名参数与错误分类的最小改动。

### 分支管理 / checkout（issue #25）

| 能力 | API | 实际 git argv |
|---|---|---|
| 创建本地分支 | `create_branch(name, Option<BranchStart>)` | `git -C <repo> branch <name> [<start>]` |
| 创建分支起点类型 | `BranchStart::Commit(Oid)` / `BranchStart::Revision(String)`（如 `origin/feature`） | 单个 argv 元素 |
| 删除本地分支 | `delete_branch(name, force)` | `git -C <repo> branch -d <name>` / `force=true` 时 `-D` |
| 显式删除远端分支 | `delete_remote_branch(remote, name)` | `git -C <repo> push <remote> --delete <name>` |
| 重命名分支 | `rename_branch(old, new)` | `git -C <repo> branch -m <old> <new>` |
| 切换本地分支 | `checkout_branch(name, BranchOpOptions)` → `CheckoutOutcome` | `git -C <repo> switch <name>` |
| detached HEAD checkout | `checkout_commit(oid, BranchOpOptions)` → `CheckoutOutcome` | `git -C <repo> switch --detach <oid>` |
| 精确 argv 辅助函数 | `create_branch_argv` / `delete_branch_argv` / `rename_branch_argv` / `checkout_branch_argv` / `checkout_commit_argv` / `delete_remote_branch_argv` | 均返回 `Vec<String>` |

`WriteOp` 映射（`GitWriteEngine::run` / `plan`）：

- `WriteOp::CreateBranch { name, start: Option<Oid> }` → `git branch <name> [<oid>]`；
- `WriteOp::DeleteBranch { name, force }` → `git branch -d|-D <name>`；
- `WriteOp::CheckoutBranch { name }` → `git switch <name>`，使用默认
  `BranchOpOptions { allow_dirty: false }`，即脏工作区会被保护性拒绝；
- `plan(&op)` 返回与 `run` 完全一致的 argv（`CheckoutBranch` 一条命令；`run` 成功时
  发 `Command` / `CommandDone`，预检拒绝时不发任何事件）；
- `rename_branch`、`delete_remote_branch`、`checkout_commit` 不在 `WriteOp` 中，只能
  经上述显式 API 调用；`Stage` / `Unstage` 见下文「暂存 / 取消暂存」一节。

### 暂存 / 取消暂存（issue #112 核心部分）

| 能力 | API | 实际 git argv |
|---|---|---|
| 暂存路径集（单文件 / 多文件 / 目录） | `stage_paths(&[PathBuf])` → `Result<StageOutcome, StageError>` | `git -C <repo> add -A -- <paths...>` |
| 暂存整个工作区 | `stage_all()` → `Result<StageOutcome, StageError>` | `git -C <repo> add -A` |
| 取消暂存路径集（已出生 HEAD） | `unstage_paths(&[PathBuf])` → `Result<UnstageOutcome, StageError>` | `git -C <repo> restore --staged -- <paths...>` |
| 取消暂存路径集（unborn HEAD 回退） | 同上 | `git -C <repo> reset -q -- <paths...>` |
| 取消暂存整个工作区 | `unstage_all()` → `Result<UnstageOutcome, StageError>` | 已出生 `git -C <repo> restore --staged -- .`；unborn `git -C <repo> reset -q -- .` |
| 精确 argv 辅助函数 | `stage_paths_argv` / `stage_all_argv` / `unstage_paths_argv` / `unstage_paths_unborn_argv` / `unstage_all_argv` / `unstage_all_unborn_argv`（同时提供自由函数 `stage_paths(repo, ..)` 与 `GitCliWriteEngine` 同名方法） | 均返回 `Vec<String>` |

`WriteOp` 对接（`GitWriteEngine::run` / `plan`）：

- `WriteOp::Stage { paths }` → `stage_paths(paths)`（`git add -A -- <paths...>`）；
  `WriteOp::Unstage { paths }` → `unstage_paths(paths)`（`git restore --staged -- <paths...>`，
  unborn HEAD 回退 `git reset -q -- <paths...>`）；
- `run` 成功发 `Command` / `CommandDone`（两者 argv 一致），返回
  `WriteOutcome { new_head: None, stdout }`；路径校验/预检/lock 冲突失败在 spawn 前
  拒绝且**不发任何事件**；git 执行失败只发 `Command`、不发 `CommandDone`；
- `plan` 返回与 `run` 完全一致的 argv；`Unstage` 的 `plan` 会只读探测
  `git rev-parse --verify --quiet HEAD` 以在 unborn HEAD 下选择 `reset -q --` 回退
  （其余 plan 分支仍不触碰文件系统）；
- 空 `paths` 列表**不表示全部**：spawn 前返回 `StageError::InvalidPath`
  （`Precondition`）且 `plan` 返回空序列；全量操作必须显式调用 `stage_all()` /
  `unstage_all()`（或经 `WriteOp` 时传入包含实际路径的列表 / `.`）。

结果与错误类型：

- `StageOutcome { stdout }`、`UnstageOutcome { stdout }`；
- `StageError::{InvalidPath { context, reason }, PathsRejected { context, paths, stderr }, Failed { error }}`
  （`kind()` / `to_write_error()` / `From<StageError> for WriteError`；
  已实现 `LockConflictError`，可直接配 `retry_on_lock`）；
  `InvalidPath` 与 `PathsRejected` 恒映射 `WriteErrorKind::Precondition`；
  `index.lock` 预检/竞态锁冲突映射 `LockConflict`（含锁路径与恢复提示）；
  权限拒绝不误判锁冲突，保留原始 stderr 并附恢复提示。

## 分支操作行为

### 创建分支

- 起点三种形态：`start = None`（当前 HEAD）、`BranchStart::Commit(oid)`（任意提交）、
  `BranchStart::Revision("origin/feature")`（任意 revision，如远端跟踪分支 tip）。
  对应命令均为 `git -C <repo> branch <name> [<start>]`（不自动加 `--track`）。
- 空名、以 `-` 开头、含 NUL 的分支名 / 起点 / remote 在 spawn 前即拒绝
  （`WriteErrorKind::Precondition`），避免被 git 误当选项；其余非法名（如含空格、
  `..`、`@{`）、已存在分支、无效起点由 git 校验，stderr 透传并映射
  `Precondition`，不落盘、不改 HEAD。
- ref 锁冲突（`*.lock`）映射 `WriteErrorKind::LockConflict` + `lock_conflict: true`。

### 删除本地分支

- `force=false` 只用 `-d`：未合并分支被 git 拒绝，映射
  `BranchError::NotMerged { branch, stderr }` → `Precondition`，消息明确写出
  "not fully merged" 与 `force=true` / `-D` 提示；分支保持原样。
- `force=true` 才使用 `-D`；argv 永不含 `--force`。
- 预检先读 `git worktree list --porcelain`：当前 worktree 正在检出的分支返回
  `BranchError::CurrentBranch`（即使 `force=true`）；被其它 worktree 检出的分支返回
  `BranchError::WorktreeOccupied`（含占用 worktree 路径），两种均映射 `Precondition`，
  不执行删除命令、不发事件。竞态下 git 自身拒绝同样映射 `Precondition` 并保留 stderr。
- 不存在的分支由 git 报错透传，映射 `Precondition`。

### 删除远端分支

- 显式调用 `delete_remote_branch(remote, name)` 才执行
  `git -C <repo> push <remote> --delete <name>`；本地 `delete_branch` 绝不隐式删远端。
- argv 精确为 7 个独立参数，永不含 `--force` / `-f` / `+` refspec。
- 远端 ref 不存在（git 报 `remote ref does not exist` / `unable to delete`）映射
  `Precondition`；其它 push / 远端 / 网络失败映射 `WriteErrorKind::Remote`；锁冲突映射
  `LockConflict`。子进程固定 `GIT_TERMINAL_PROMPT=0`，不会等待终端输入。

### 重命名分支

- `rename_branch(old, new)` 执行 `git branch -m <old> <new>`；支持重命名当前分支
  （HEAD 仍附着到新分支名、提交 oid 不变）与非当前分支（原 ref 移走，ref 指向同一提交）。
- 源分支不存在、目标已存在、非法名由 git 报错透传，映射 `Precondition`；锁冲突映射
  `LockConflict`。

### checkout、detached HEAD 与脏工作区保护

- `checkout_branch(name, options)` 使用 `git switch <name>`（不是 `git checkout`），
  只切换本地分支；要从远端跟踪分支建立本地分支，先用 `create_branch` +
  `BranchStart::Revision("origin/<branch>")`，再 `checkout_branch`。
- 预检顺序：① 分支名合法性（空 / `-` 开头 / NUL）；② `git worktree list --porcelain`
  检查目标分支是否被其它 worktree 检出（当前 worktree 自身不算占用），命中返回
  `BranchError::WorktreeOccupied { branch, worktree_path }`，错误消息含占用路径；
  ③ 若 `allow_dirty == false`（默认），用
  `git status --porcelain=v1 --untracked-files=normal` 检测 staged / unstaged /
  untracked 任一非空即返回 `BranchError::DirtyWorktree { status }`。预检失败不会执行
  变更命令，也不会发出 `WriteEvent`。
- `allow_dirty == true` 跳过本 crate 的脏检查，直接交给 `git switch`：本地改动/未跟踪
  文件若与目标分支不冲突会被 git 原样带到目标分支；若会被覆盖，git 自身拒绝，错误
  映射 `Precondition`，消息明确指出 `would be overwritten`，HEAD / 工作区不变。
- `checkout_commit(oid, options)` 使用 `git switch --detach <oid>`，脏工作区保护与
  `checkout_branch` 相同（默认 `DirtyWorktree`，可 `allow_dirty`）；成功后返回
  `CheckoutOutcome { head, branch: None, detached: true, detached_notice: Some(...) }`，
  提示文案为 `detached HEAD at <oid>; no branch is checked out ...`；不存在的 oid 由
  git 拒绝并映射 `Precondition`，HEAD 不变。`checkout_branch` 成功返回
  `detached: false`、`branch: Some(<当前分支名>)`、`detached_notice: None`。
- 所有 checkout 选项由 `BranchOpOptions { allow_dirty: bool }` 控制
  （`BranchOpOptions::new()` 默认保护；`.with_allow_dirty(true)` 显式放行）。

### 分支错误模型

| `BranchError` 变体 | `WriteErrorKind` | 说明 |
|---|---|---|
| `DirtyWorktree { status }` | `Precondition` | 有 staged/unstaged/untracked，需 `allow_dirty=true` 确认 |
| `WorktreeOccupied { branch, worktree_path }` | `Precondition` | checkout 或删除被其它 worktree 占用分支，含路径 |
| `CurrentBranch { branch }` | `Precondition` | 删除当前 worktree 正在检出的分支 |
| `NotMerged { branch, stderr }` | `Precondition` | `-d` 删除未完全合并分支被拒，提示 `force=true` / `-D` |
| `Failed { error }` | 由内部 `WriteError.kind` 决定 | 参数校验 / git 失败（`Precondition`）、锁冲突（`LockConflict`）、远端（`Remote`）、spawn（`Spawn`）等 |

`BranchError::kind()`、`to_write_error()`、`worktree_path()`、`dirty_status()` 提供
结构化读取；`impl From<BranchError> for WriteError` 供 trait `run` 映射。

### merge / rebase（issue #26）

| 能力 | API | 实际 git argv |
|---|---|---|
| 合并分支（默认 / `--no-ff` / `--ff-only`） | `merge_branch(target, MergeOptions)` → `Result<MergeResult, MergeRebaseError>` | `git -C <repo> merge [--no-ff\|--ff-only] --no-edit <target>` |
| 合并精确 argv | `merge_argv(target, options)` | 同上 |
| 继续 / 中止 merge | `continue_merge()` / `abort_merge()` → `MergeResult` / `AbortOutcome` | `git -C <repo> merge --continue` / `merge --abort` |
| 普通 rebase | `rebase_onto(upstream, RebaseOptions)` → `Result<RebaseResult, MergeRebaseError>` | `git -C <repo> rebase <upstream>` |
| 交互式 rebase（todo 重排） | `interactive_rebase(base, Vec<TodoItem>)` / `interactive_rebase_with_options(base, todo, options)` → `Result<RebaseResult, MergeRebaseError>` | `git -C <repo> rebase -i <base>` + 子进程环境 `GIT_SEQUENCE_EDITOR` / `GIT_EDITOR` 临时脚本 |
| 继续 / 中止 rebase | `continue_rebase()` → `RebaseResult` / `abort_rebase()` → `AbortOutcome` | `git -C <repo> rebase --continue` / `rebase --abort` |
| 精确 argv 辅助函数 | `rebase_argv` / `interactive_rebase_argv` / `continue_merge_argv` / `abort_merge_argv` / `continue_rebase_argv` / `abort_rebase_argv` | 均返回 `Vec<String>` |

`MergeOptions { strategy: MergeStrategy, allow_dirty: bool }`：
`MergeStrategy::{Default, NoFf, FfOnly}`（`MergeOptions::no_ff()` / `ff_only()` 便捷构造）；
`RebaseOptions { allow_dirty: bool }`。

结果类型：

- `MergeResult::Clean(MergeSuccess { status, head, stdout })`，`MergeStatus::{FastForward, MergeCommit, UpToDate}`；
- `MergeResult::Conflict(ConflictInfo { state, files, stdout, stderr })`，
  `state` 来自 `conflict::detect_conflict_state`，`files` 来自 `conflict::list_conflicts`
  （含 stage 1/2/3 的 OID）；`ConflictInfo::paths()` 返回路径列表；
- `RebaseResult::Completed(RebaseSuccess { head, stdout })` / `RebaseResult::Conflict(ConflictInfo)`；
- `AbortOutcome { head, stdout }`（abort 后恢复的 HEAD）；
- `TodoItem::{Pick(Oid), Reword(Oid, String), Squash(Oid), Fixup(Oid), Drop(Oid)}`
  （`TodoItem::oid()` / `keyword()`）。

`GitWriteEngine::run` / `plan` 未新增变体：`crates/git-engine` 的 `WriteOp` 没有
Merge/Rebase 枚举（本任务不改 `crates/git-engine`），因此 merge/rebase 只能经上述
`GitCliWriteEngine` 显式 API 调用。

### stash 与 tag（issue #28 核心部分）

stash：

| 能力 | API | 实际 git argv |
|---|---|---|
| 推送 stash | `stash_push(StashPushOptions)` → `Result<StashPushResult, StashError>` | `git -C <repo> stash push [-u] [-m <message>] [-- <paths...>]` |
| 列出 stash | `stash_list()` → `Result<Vec<StashEntry>, StashError>` | `git -C <repo> stash list --format=%H%x00%gd%x00%ct%x00%gs` |
| 应用 stash（保留） | `stash_apply(Option<&str>)` → `Result<StashApplyResult, StashError>` | `git -C <repo> stash apply <stash_ref>` |
| 弹出 stash（冲突保留） | `stash_pop(Option<&str>)` → `Result<StashApplyResult, StashError>` | `git -C <repo> stash pop <stash_ref>` |
| 删除 stash | `stash_drop(Option<&str>)` → `Result<StashDropOutcome, StashError>` | `git -C <repo> stash drop <stash_ref>` |
| 精确 argv 辅助函数 | `stash_push_argv` / `stash_apply_argv` / `stash_pop_argv` / `stash_drop_argv` | 均返回 `Vec<String>` |

`StashPushOptions { include_untracked, message, paths }`（`new()` / `with_include_untracked` /
`with_message` / `with_paths`）；`stash_ref: None` 统一解析为 `DEFAULT_STASH_REF = "stash@{0}"`
并显式写进 argv。结果类型：

- `StashPushResult::{Created(StashPushOutcome), NoChanges { stdout }}`；`StashPushOutcome { stash_ref, oid, message, timestamp, stdout }`；
- `StashEntry { stash_ref, index, oid, message, timestamp }`（`message` 为 reflog subject，
  命名 stash 形如 `On main: <message>`，默认形如 `WIP on main: <oid> <subject>`）；
- `StashApplyResult::{Applied(StashApplyOutcome), Conflict(StashConflict)}`；
  `StashApplyOutcome { stash_ref, oid, stash_preserved, stdout, stderr }`；
  `StashConflict { stash_ref, oid, stash_preserved, files, state, stdout, stderr, exit_code }`
  （`files` 来自 `conflict::list_conflicts`，`state` 来自 `conflict::detect_conflict_state`）；
- `StashDropOutcome { stash_ref, oid, stdout }`；
- `StashError::{NotFound { stash_ref, stderr }, Failed { error }}`（`kind()` / `to_write_error()` / `From<StashError> for WriteError`）。

tag：

| 能力 | API | 实际 git argv |
|---|---|---|
| 创建轻量 tag | `create_tag(CreateTagRequest { name, target: None, annotate: false, message: None })` | `git -C <repo> tag <name> [<target>]` |
| 创建附注 tag | `create_tag(CreateTagRequest { name, target, annotate: true, message: Some(msg), sign: false })` | `git -C <repo> tag -a <name> -m <msg> [<target>]` |
| 创建签名附注 tag | `create_tag(CreateTagRequest::annotated(name, msg).with_sign(true))` | `git -C <repo> tag -s <name> -m <msg> [<target>]` |
| 删除本地 tag | `delete_tag(name)` → `Result<TagDeleteOutcome, TagError>` | `git -C <repo> tag -d <name>` |
| 推送 tag 到远端 | `push_tag(remote, name)` → `Result<WriteOutcome, TagError>` | `git -C <repo> push <remote> <name>` |
| 显式删除远端 tag（可选扩展） | `delete_remote_tag(remote, name)` → `Result<WriteOutcome, TagError>` | `git -C <repo> push <remote> --delete refs/tags/<name>` |
| 列出 tag | `list_tags()` → `Result<Vec<TagEntry>, TagError>` | `git -C <repo> for-each-ref --sort=refname --format=... refs/tags` |
| 精确 argv 辅助函数 | `create_tag_argv` / `create_tag_file_argv` / `delete_tag_argv` / `push_tag_argv` / `delete_remote_tag_argv` | 均返回 `Vec<String>` |

`CreateTagRequest`（`lightweight(name)` / `annotated(name, message)` / `with_target` / `with_annotate` /
`with_message` / `with_sign`）字段 `name`、`target: Option<Oid>`、`annotate`、
`message: Option<String>`、`sign: bool`。
结果类型：

- `TagOutcome { name, refname, oid, peeled_oid, annotated, stdout }`（附注 tag 的 `oid` 为新 tag
  对象、`peeled_oid` 为解引用目标；轻量 tag 的 `oid` 即目标提交、`peeled_oid = None`）；
- `TagDeleteOutcome { name, stdout }`；
- `TagEntry { name, refname, oid, object_type, annotated, peeled_oid, tagger_name, tagger_email, tagger_time }`
  （`tagger_email` 去掉尖括号；轻量 tag 的 tagger 字段与 `peeled_oid` 为 `None`）；
- `TagError::{AlreadyExists, InvalidName { name, reason, stderr }, NotFound, EmptyMessage { name }, SignedTagRequiresAnnotation { name }, SigningFailed { kind, name, error }, Failed { error }}`
  （`kind()` / `to_write_error()` / `From<TagError> for WriteError`）。

`WriteOp` 对接（`GitWriteEngine::run` / `plan`）：

- `WriteOp::Stash { include_untracked, message }` → `stash push [-u] [-m <message>]`
  （`paths` 为空；无改动时仍成功并返回 stdout，`new_head = None`）；
- `WriteOp::StashPop { stash_ref }` → `stash pop <stash_ref 或 stash@{0}>`；
  冲突返回 `WriteErrorKind::Conflict`，消息明确写出 `stash preserved (still in git stash list as <ref>)`
  与冲突路径，`stderr` 字段含 git 合并输出（`stdout`+`stderr`），此时只发 `Command` 事件、不发
  `CommandDone`；
- `WriteOp::Tag { name, annotate, target, message_file }` → 轻量
  `tag <name> [<target>]`；附注 `tag -a <name> -F <message_file> [<target>]`
  （`message_file` 必须存在且含非空白内容，否则 spawn 前 `Precondition`，绝不打开编辑器；
  轻量 tag 携带 `message_file` 同样拒绝）；
- `plan` 返回与 `run` 一致的 argv（纯函数，不校验名称/消息；`Tag` 的无效组合在 `run` 里
  于 spawn 前拒绝且不发事件）。

### reflog（issue #30 核心部分）

| 能力 | API | 实际 git argv |
|---|---|---|
| 列出 reflog（默认 `HEAD`，可指定 refname） | `reflog_list(repo, Option<&str>)` / `GitCliWriteEngine::reflog_list` → `Result<Vec<ReflogEntry>, ReflogError>` | `git -C <repo> reflog show <ref\|HEAD> --format=%H%x00%gD%x00%gs%x00%gn%x00%ge%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%s` |
| 单条详情 | `reflog_show(repo, selector)` / `GitCliWriteEngine::reflog_show` → `Result<ReflogEntry, ReflogError>` | 拆解 `<ref>@{<n>}` 后复用列表命令（按 selector 的 `index` 取对应条目） |
| 恢复到 reflog 条目（默认 `--hard`） | `reset_to_reflog_entry(repo, target, ResetToReflogOptions)` / `GitCliWriteEngine::reset_to_reflog_entry` → `Result<ResetOutcome, ReflogError>` | 先解析为完整 oid，再显式 `git -C <repo> reset --hard\|--mixed\|--soft <oid>` |
| 精确 argv（plan / dry-run） | `reflog_list_argv(repo, Option<&str>)` / `reset_to_reflog_argv(repo, target, ResetMode)` 及引擎同名方法 | 同上；`reflog_list` 执行的参数切片与 `reflog_list_argv` 逐元素一致 |

`ReflogEntry` 字段：`selector`（如 `HEAD@{0}`、`main@{2}`）、`index`（`@{n}` 的
`n`，0 为最新）、`refname`（selector 前缀，如 `HEAD` / `main` / `refs/heads/main`）、
`old_oid`、`new_oid`、`reflog_name` / `reflog_email`（`%gn` / `%ge`，执行更新的
reflog 身份）、`author_name` / `author_email` / `author_time`（`%an` / `%ae` / `%at`，
Unix 秒）、`committer_name` / `committer_email` / `committer_time`（`%cn` / `%ce` /
`%ct`）、`subject`（commit 标题 `%s`）、`action`（从 reflog message 解析的动作基词：
`commit` / `reset` / `rebase` / `checkout` / `merge` / `branch` …，`commit (initial):`
归一为 `commit`，`rebase (finish):` 归一为 `rebase`）、`message`（完整 reflog
message `%gs`）；`moves_ref()` 判断 `old_oid != new_oid`。`parse_reflog_action`
公开可单独使用。

`ResetMode::{Hard, Mixed, Soft}`（默认 `Hard`）与
`ResetToReflogOptions { mode, allow_dirty }`（默认 `{ Hard, false }`；
`ResetToReflogOptions::new()` / `.with_mode()` / `.with_allow_dirty()`）；
`ResetOutcome { previous_head: Option<String>, head, target_oid, mode, stdout }`。

行为与安全策略：

- **列表**：默认 `HEAD` 显式写入 argv；`None` → `HEAD`。输出按 git 顺序（最新在前，
  `HEAD@{0}`、`HEAD@{1}` …）；`feature` / `refs/heads/feature` 等显式 refname 的
  selector 前缀与 `%gD` 一致。`git reflog show` 格式占位符不暴露 old oid，本 crate
  只读解析 `<git-path>/logs/<ref>` 的原始行（newest-first 对齐）填入精确 `old_oid`；
  读取失败或条目数不匹配时退化为相邻条目的 `new_oid` 链（最旧条目落为同长度全零
  oid）。`git reflog show` 输出中的 `%gD`/`%gn`/`%ge` 等不依赖英文 locale。
- **空 / 过期 reflog**：git 退出 0 且无输出 → `Ok(Vec::new())`（已过期但 ref 仍存在）。
  未出生分支 / 不存在的 refname（git 报 `unknown revision` / `ambiguous argument` /
  `no reflog` 等）→ `ReflogError::RefNotFound { refname, stderr }`（`Precondition`）。
  空 / 空白 / 前导 `-` / 含 NUL 的 refname 在 spawn 前拒绝（`Failed` + `Precondition`）。
- **单条详情**：`reflog_show(selector)` 要求 `<ref>@{<n>}`（`@{n}` 规范化为
  `HEAD@{n}`）；越界、格式错误、未知 ref、过期/空 reflog 均返回
  `ReflogError::InvalidSelector`（`Precondition`）。返回条目的 selector 是规范化后的
  `%gD` 形式（如 `@{0}` → `HEAD@{0}`）。
- **恢复目标解析**：`target` 是 `HEAD@{1}` / `main@{0}` 等 selector 时，通过真实
  reflog 条目解析其 `new_oid`（避免 `git rev-parse HEAD@{0}` 在过期 reflog 上仍回落
  `HEAD` 的歧义）；否则用 `git rev-parse --verify <target>^{commit}` 解析 oid / revision
  （非 commit 对象、不存在 oid、无效 revision → `InvalidSelector` + `Precondition`）。
  实际传给 `git reset` 的是解析后的完整 oid（不是原始 selector）。
- **reset 模式**：默认 `--hard`（移动当前分支/HEAD、重置 index 与工作区，**永久丢弃**
  已跟踪文件本地改动并覆盖与目标树冲突的未跟踪文件；实测 Git 2.55 会覆盖冲突的
  untracked 文件，不冲突的 untracked 保留）；`--mixed` 重置 index、保留工作区文件；
  `--soft` 只移动 HEAD（及当前分支），index 与工作区不变。API 本身就是调用方的显式
  确认，本 crate 不自动 reset，也绝不 push / force push。
- **脏工作区保护**：默认（`allow_dirty = false`）对**所有**模式先跑
  `git status --porcelain=v1 --untracked-files=normal`，staged / unstaged / untracked
  任一非空 → `ReflogError::DirtyWorktree { status }`（`Precondition`），不执行 reset，
  HEAD / index / 工作区 / reflog 均不变。`allow_dirty = true` 才放行（`--hard` 的破坏性
  语义见上）。预检顺序：参数校验 → `index.lock` / 只读仓库预检 → 目标解析 → 脏检查 →
  执行；拒绝时不发 `WriteEvent`（本模块显式 API 不暴露事件回调，`WriteOp` 无 Reflog
  变体，不改 `crates/git-engine`）。
- **错误映射**：`ReflogError::{DirtyWorktree, InvalidSelector, RefNotFound}` →
  `WriteErrorKind::Precondition`；`Failed { error }` 保留内部 `WriteError.kind`
  （`index.lock` / 权限 / spawn / 其它）；reset 后读回 HEAD 失败返回 `Failed { Other }`
  并说明 reset 可能已完成。`kind()` / `to_write_error()` / `dirty_status()` /
  `From<ReflogError> for WriteError` 提供结构化读取；`ReflogError` 实现
  `LockConflictError`，可在 `retry_on_lock` 中使用。
- **安全红线**：所有 argv 为独立参数数组；reset argv 永不含 `--force` / `-f` /
  `--force-with-lease` / `--no-verify`，也绝不包含 `push`；含 `;` / 空格的
  selector/ref 保持单个 argv 元素且实际调用被拒绝、不产生任何 shell 文件。写 reset
  前走 `safety::preflight_write`（`index.lock` 检测 / 只读检查），只读列表固定
  `GIT_OPTIONAL_LOCKS=0`。
- **未提供**：reflog 过期的 prune/delete API、跨 ref 的全局 reflog 视图、`--date`
  相对 selector（如 `HEAD@{yesterday}`）与 reflog 视图 UI（入口挂 Commit Graph/侧栏，
  拆分到后续 UI issue，未改 `crates/ui-workbench` / `crates/github`）。

## 提交硬性不变量

1. **只以 `-F <临时文件>` 传参，绝不用 `-m`**：`CommitRequest.message` 原样写入
   新建唯一临时文件（`create_new`；Unix 权限 0600），执行
   `git -C <repo> -c core.editor=true commit [--amend] [--allow-empty] -F <file>`。
   临时消息文件与 trace2 记录文件用 RAII 守卫，成功或失败都删除；
   `WriteOp::Commit` 调用方提供的 `message_file` 不会被删除。
2. **绝不自动 `--no-verify`**：argv 构造没有该分支；`tests/commit_e2e.rs` 对所有
   `amend`/`allow_empty` 组合断言 argv 不含 `--no-verify` 与 `-m`；并用真实
   `pre-commit` 钩子默认运行来证明没有被跳过。
3. **不调用编辑器、不挂起**：子进程环境固定 `GIT_TERMINAL_PROMPT=0`、
   `GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`，argv 同时带
   `-c core.editor=true`。测试把仓库 `core.editor` 指向会写标记文件的脚本，提交仍
   成功且标记文件不存在。分支预检只读命令额外固定 `GIT_OPTIONAL_LOCKS=0`。
4. **`final_message` 以 git 实际写入为准**：提交成功后用
   `git cat-file commit HEAD` 读取提交对象，取首个空行（`\n\n`）之后的原始消息
   （UTF-8 lossy，保留对象中存储的结尾 `\n`），新 oid 由 `git rev-parse --verify HEAD`
   读回。实测 `git log -1 --format=%B` 会额外再补一个空行（对象内 `subj\n` 经
   `%B` 输出为 `subj\n\n`），因此选用 `cat-file commit` 避免歧义。
5. **失败保留草稿**：无改动、空消息、`index.lock` 冲突等返回 `CommitError::Failed
   { error, draft }`；钩子拒绝返回 `CommitError::Rejected { hook_output, draft }`；
   trait `run` 映射为 `WriteErrorKind::HookRejected` + `WriteError.hook_rejected`。
6. **错误映射**：`index.lock` / `HEAD.lock` / `Unable to create ...lock` →
   `LockConflict` + `lock_conflict: true`；无暂存改动、空消息、无可 amend 提交、
   无法读取消息文件等 → `Precondition`；钩子非零退出 → `HookRejected`；
   spawn 失败 → `Spawn`；其余 → `Other`。

## 写操作安全（issue #31）

### index.lock 检测、错误提示与 worktree 解析

- 所有已实现的写操作（commit / branch create·delete·rename（含远端删除）/
  checkout / merge / rebase / stash push·apply·pop·drop / tag create·delete
  （含 push / remote delete），以及显式 `WriteOp` 路径）在 spawn `git` 之前先
  解析当前 worktree 的 `index.lock`：
  `git -C <repo> rev-parse --git-path index.lock`。普通仓库得到
  `<repo>/.git/index.lock`；linked worktree 得到
  `<common-git-dir>/worktrees/<name>/index.lock`（每个 worktree 的 index 独立，
  主 worktree 的 `.git/index.lock` 不会阻断 linked worktree，反之亦然）。
- 检测到 lock 存在立即返回 `WriteErrorKind::LockConflict` + `lock_conflict: true`，
  不执行 git、不发 `WriteEvent::Command`、不改 index/HEAD/worktree、不遗留临时文件。
  错误消息包含解析后的完整 lock 路径，以及可能占用者（运行中的 git 命令、IDE/GUI
  刷新、watcher、后台 fetch 或崩溃进程留下的 stale lock）、确认方式（等待当前
  git 操作结束、检查进程列表 / `git status`）与手工清理步骤；并明确说明
  `git-write never deletes index.lock automatically`。
- 若预检通过但 git 仍报告锁冲突（竞态或 ref 锁如 `refs/heads/<name>.lock`，
  `Unable to create '<path>': File exists` / `Another git process seems to be
  running`），同样映射 `LockConflict`，并从输出提取 lock 路径附上同样的恢复建议。
- 权限拒绝（`Permission denied` / `Access is denied` / 只读文件系统）**不会**被误判
  为 `LockConflict`：`lock_conflict=false`，映射 `Other` 并在消息中附加恢复写权限
  的建议（保留原始 stderr）。预检也会识别 index 文件或 gitdir 的只读权限/属性
  （Windows `attrib +R` 等价于 Rust `set_readonly`；Unix `chmod`），在 spawn 前直接
  返回同样的清晰权限错误，避免只读 index 在 Unix rename 语义下被静默替换。
- 公开 API：`index_lock_path(repo) -> Result<PathBuf, WriteError>`、
  `detect_index_lock(repo) -> Option<PathBuf>`（存在时返回解析后的路径）。

### 重试策略 `retry_on_lock`

```rust
let policy = RetryPolicy { attempts: 3, backoff: Duration::from_millis(100) };
let result = retry_on_lock(|| engine.commit(request), policy);
```

- `RetryPolicy { attempts, backoff }`：`attempts` 为总尝试次数（含首次；0 按 1 处理），
  `backoff` 为两次尝试之间的固定等待间隔；默认
  `DEFAULT_LOCK_RETRY_ATTEMPTS = 3`、`DEFAULT_LOCK_RETRY_BACKOFF = 100ms`，可用
  `RetryPolicy::new(attempts, backoff)` / `.with_attempts()` / `.with_backoff()` 配置。
- 仅对 `LockConflict`（实现 `LockConflictError` 的 `WriteError` / `CommitError` /
  `BranchError` / `MergeRebaseError` / `ReflogError` / `StashError` / `TagError`，
  `kind() == LockConflict`）退避重试；非锁错误立即返回、不重试。
- 尝试耗尽时返回最后一次错误，消息追加
  `retry exhausted after N attempt(s)`；错误仍保留 lock 路径、恢复建议与原始上下文。
- `retry_on_lock` **绝不**删除 `index.lock`，也不在重试之间修改仓库。

### 显式清理 `remove_stale_index_lock`（默认绝不自动清理）

- `remove_stale_index_lock(repo) -> Result<Option<PathBuf>, WriteError>` 只在调用方
  **显式**调用时删除当前 worktree 的 `index.lock`（返回被删路径；不存在返回
  `Ok(None)`）。本 crate 的任何写操作、`retry_on_lock`、错误恢复路径都不会自动调用它。
- **风险**：该函数不判断锁的年龄/持有者，也不检查是否有其他 git 进程或 IDE 正在写入；
  在另一个进程持有锁时删除可能导致 index 损坏或并发写交错。调用前必须确认没有 git
  操作进行中（等待 IDE/后台 fetch 结束、检查进程列表），手工清理命令等价于：
  `rm <git-path>/index.lock`（Windows 删除 `<git-path>\index.lock`）。函数文档注释
  已写明该风险；仅在确认 stale 后调用。

### 失败不损坏不变量

- 所有写操作只通过系统 `git` CLI 的原子锁/临时文件机制落盘；本 crate 的预检、重试与
  显式解 lock 不写 index/worktree。commit 在预检失败（含 lock）时甚至不创建临时消息
  文件；成功或失败都会清理临时消息/trace2 文件。
- 失败（lock / 权限拒绝 / 钩子拒绝 / 签名失败 / 进程中途 kill）后：HEAD 不变、
  `git ls-files -s` 条目一致、工作区文件内容与 `git status --porcelain` 一致、
  仓库仍可读；钩子拒绝/签名失败时用户提交草稿原样保留，签名失败绝不降级为未签名提交。
  注：git 自身在进入 hook/签名阶段可能刷新 index 的 cache-tree（TREE）等内部扩展，
  字节可能变化，但缓存树不改变任何条目语义；测试按 `git ls-files -s` 校验语义完整性
  （lock / 权限失败路径则校验 `.git/index` 字节完全不变）。
- 崩溃后自查与恢复建议：
  1. 确认没有 git/IDE 进程正在使用该仓库；
  2. 若有 `<git-path>/index.lock` 残留，确认 stale 后用
     `remove_stale_index_lock(repo)` 或手工删除 lock（不要在有进程写入时删除）；
  3. 运行 `git status`（应可正常读取 index/worktree）与
     `git fsck --no-progress`（应无损坏对象/引用报错），必要时 `git ls-files -s`
     与操作前输出对比；
  4. 重新发起写操作（或先 `retry_on_lock` 自动等待重试）。

### 故障注入测试与磁盘满说明

- `crates/git-write/tests/write_safety_e2e.rs`（10 项，全部真实临时 git 仓库，不 mock）：
  - index.lock 手工创建 → commit / `WriteOp::Commit` / branch create·delete·rename /
    checkout branch·commit / stash push·apply·pop·drop / tag create·delete / merge /
    rebase / interactive rebase / continue·abort 全部返回 `LockConflict`（含路径与恢复
    建议）、不发事件、index 字节与 HEAD/worktree 不变、lock 原样保留；删除 lock 后重试成功；
  - linked worktree：`index_lock_path` 解析到 `.git/worktrees/<name>/index.lock`；
    主 worktree lock 不阻断 linked worktree；linked lock 阻断并带出该路径；
  - `retry_on_lock`：锁定后后台释放 → 重试成功；始终锁定 → 尝试次数耗尽、错误含
    lock 路径与 `retry exhausted after 3 attempt(s)`、lock 仍在且仓库不变；非锁错误不重试；
    默认策略值与 `RetryPolicy` 归一化；
  - `remove_stale_index_lock` 仅显式调用生效、二次调用返回 `None`、失败写操作不自动删除；
  - 权限拒绝（Windows `icacls` 拒绝 `.git` 写/追加 ACL；Unix 非 root 下
    `chmod 0555 .git`）：commit / branch / stash 失败映射清晰权限错误（不是
    `LockConflict`），index 字节/HEAD/worktree 不变；恢复权限后 commit/branch/stash 正常；
  - index 文件只读（Rust `set_readonly(true)`，Windows 即只读属性、Unix 去写位）：
    commit 预检即返回清晰权限错误（非 `LockConflict`），index 字节/HEAD/worktree
    不变；恢复权限后提交成功；
  - 钩子拒绝（`pre-commit exit 9`）与签名失败（缺失 gpg program）后 index 语义、
    HEAD、工作区不变，`git status` / `git fsck --no-progress` 正常，失败后仓库可继续提交；
  - 进程中途 kill：测试二进制子进程执行 commit，`pre-commit` 长睡眠 hook 写 marker 后
    父进程 kill 整个进程树（Windows `taskkill /T /F`；Unix 进程组 `kill -9 -<pgid>`）；
    确认无残留锁（若有则显式清理）后 `git status`、`git fsck --no-progress`、
    `git ls-files -s`、HEAD 与工作区一致，随后提交成功。
- **磁盘满：未做真磁盘满注入**（避免在本机填满磁盘的真实风险）。本仓库未用 mock
  冒充该用例。可选替代验证（均需额外权限/环境，本次未执行）：把仓库放到小容量
  loopback 文件系统（Linux `mkfs.ext4` + `mount`）、小配额 tmpfs/APFS 卷、Windows
  小 VHD 卷，或用写失败的 FUSE/文件系统配额；也可在只读挂载上验证写失败不损坏
  （与权限拒绝同类的失败路径，但不等价于 ENOSPC 中途失败）。若要精确注入 ENOSPC，
  需要外部 `LD_PRELOAD`/API hook 包装器，当前未纳入测试。

## 分支 argv 红线

- 所有命令以 `["git", "-C", <repo>, <subcommand>, ...]` 形式逐参数构造；分支名、
  remote、oid、路径都是独立 argv 元素，绝不拼 shell 字符串，也不经过 `sh -c` /
  `cmd /C`。
- 分支 argv 永不含 `--force`、`-f`、`--force-with-lease`、`--no-verify` 或 `+` refspec；
  强制删除只能在 `delete_branch(name, true)` / `WriteOp::DeleteBranch { force: true }`
  时使用 `-D`。远端删除只走 `push <remote> --delete <name>`。
- 非法/恶意形态的名称（含空格、分号等）在 argv 中保持为单个元素；测试断言含
  `feature; touch pwned` 的 argv 长度与元素完全精确、不产生任何 shell 命令，并且
  实际执行被 git 作为非法分支名拒绝。

## Stage / Unstage 行为（issue #112 核心部分，实测 Git 2.55.0.windows.3）

- **精确 argv**：
  - `stage_paths`：`git -C <repo> add -A -- <path1> <path2> ...`（每个路径是独立 argv
    元素；`--` 之后前导 `-` 的文件名按路径处理，实测 `-dash.txt` 可暂存/取消暂存）；
  - `stage_all`：`git -C <repo> add -A`（无 pathspec，`-C <repo>` 固定 cwd 为仓库根）；
  - `unstage_paths`（已出生 HEAD）：`git -C <repo> restore --staged -- <paths...>`；
  - `unstage_paths`（unborn HEAD）：`git -C <repo> reset -q -- <paths...>`；
  - `unstage_all`（已出生）：`git -C <repo> restore --staged -- .`；
  - `unstage_all`（unborn）：`git -C <repo> reset -q -- .`。
- **stage 语义**：`git add -A -- <paths>` 一次覆盖修改、未跟踪新增与已跟踪文件删除
  （实测 `--name-status` 显示 `M` / `A` / `D`）；改名（删除旧路径 + 未跟踪新路径）
  需把旧路径与新路径都放入路径集（`git diff --cached --name-status -M` 显示
  `R100 old new`），或使用 `stage_all`；目录路径递归覆盖其下全部变化；只影响路径集
  匹配的条目，不触碰其它文件。`stage_all` 覆盖整个工作区（含未跟踪文件），遵守
  `.gitignore`（被忽略文件不被添加）。
- **unstage 语义**：已出生 HEAD 用 `git restore --staged` 将索引条目恢复为 `HEAD`，
  **工作区内容不变**：已 stage 的修改取消后保留工作区改动（status ` M`）；已 stage
  的删除取消后工作区仍缺失（` D`，索引恢复 HEAD 内容）；已 stage 的 rename 取消后
  旧路径回到索引、新路径回到 untracked（` D old` + `?? new`），工作区文件不动。
  `unstage_all` 在干净索引上幂等成功。
- **unborn HEAD**（`git init` 后尚无提交）：Git 2.55 上 `git restore --staged` 与
  `git reset -q HEAD --`（显式 `HEAD`）报 `fatal: could not resolve 'HEAD'`，因此
  改用不带 revision 参数的 `git reset -q -- <paths|.>`（git 自 1.8.3 起在 unborn
  分支按空树重置索引，不触碰工作区；实测可清空索引且文件保留为 untracked）。
  **未选** `git rm --cached -r --`：当暂存内容与工作区不同（如 stage 后继续修改文件）
  时它报 `staged content different from both the file and the HEAD (use -f to force
  removal)`，本 crate 永不 force。unborn 下 `unstage_paths` 还会先以只读
  `git ls-files --cached -z -- <path>` 逐路径确认索引中存在匹配条目（`git reset`
  对未匹配 pathspec 静默退出 0），未匹配即返回 `PathsRejected`（`Precondition`）且
  不改索引；混合有效/无效路径时与已出生 HEAD 下 `git restore --staged` 的原子失败一致。
  `unstage_all` 在空索引 unborn 仓库同样幂等成功。
- **路径校验**：接受仓库相对路径与仓库内绝对路径（实测 `git add` / `git restore
  --staged` 均接受仓库内绝对路径）；`../` 逃出仓库、仓库外绝对路径、不存在路径、
  被 `.gitignore` 忽略的路径由 git 拒绝并映射 `PathsRejected` → `Precondition`
  （保留原始 stderr；忽略路径绝不 `-f` 强制添加）；空路径、含 NUL、以 `:` 开头
  （pathspec magic 如 `:(exclude)a.txt`）在 spawn 前返回 `InvalidPath` →
  `Precondition`。含空格/分号的路径保持单个 argv 元素，不经过 shell。
- **安全**：argv 数组传参，绝不拼 shell 字符串；所有 argv 永不含 `-f`、`--force`、
  `-D`、`--no-verify`；不 force、不触碰路径集之外的文件；子进程固定
  `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`；spawn 前
  `index.lock` 预检 + 只读仓库检查，锁冲突返回 `LockConflict` 且不发事件；可配
  `retry_on_lock` 在锁释放后成功、耗尽附 `retry exhausted after N attempt(s)`。
- **版本限制**：已出生 HEAD 的 `unstage` 使用 `git restore`（Git 2.23+）；未对更旧
  git 做自动回退（仅在文档声明限制）。unborn 回退仅依赖 `git reset`（1.8.3+）。

## merge / rebase 行为

### merge

- **argv**：`merge_argv(target, options)` 精确产生
  `git -C <repo> merge [--no-ff|--ff-only] --no-edit <target>`
  （`Default` 无策略选项；`--no-edit` 保证不打开编辑器；子进程环境固定
  `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`）。
- **操作前保护顺序**：
  1. revision 校验：空/全空白、以 `-` 开头、含 NUL → `Failed { Precondition }`（spawn 前拒绝，防选项注入）；
  2. 进行中操作检测（`conflict::detect_conflict_state`）：存在 merge / rebase /
     cherry-pick / revert → `MergeRebaseError::InProgress { operation, rebase_kind, git_dir }`
     （即使工作区因冲突而 dirty，先报 `InProgress`）；
  3. 脏工作区检测：`allow_dirty == false`（默认）时运行
     `git status --porcelain=v1 --untracked-files=normal`，staged / unstaged /
     untracked 任一非空 → `DirtyWorktree { status }`；`allow_dirty == true` 跳过本
     crate 的脏检查，直接交给 `git merge`（git 仍会在本地改动/未跟踪文件将被覆盖时拒绝）；
  4. 目标解析：`git rev-parse --verify <target>^{commit}`，无效 revision/不存在
     → `Failed { Precondition }`（尚未执行 merge，不改变 HEAD/index/工作区）。
  预检失败不会执行任何变更命令。
- **成功分类**：merge 成功后读回新 HEAD，与 merge 前 HEAD 及解析出的目标提交
  oid 比较：HEAD 未变 → `UpToDate`；新 HEAD == 目标提交 → `FastForward`；
  其它（新建了 merge commit，例如 `--no-ff` 或历史已分叉）→ `MergeCommit`。
  `--ff-only` 遇到不可快进历史 → git 拒绝，映射 `Failed { Precondition }`，仓库不变。
- **冲突暂停**：git 非零退出后，若 `detect_conflict_state` 为 `Merge` 且
  `list_conflicts` 非空 → 返回 `MergeResult::Conflict(ConflictInfo)`；仓库保持在
  merge 进行中（`MERGE_HEAD` + index unmerged stages），**绝不隐式 `git add` /
  `--continue` / `--abort`**。冲突解决器（`crates/conflict`）负责落盘与显式
  `stage_resolved`（`git add -- <path>`），之后调用 `continue_merge`。
- **钩子拒绝与冲突的区分**：`git merge --no-ff` 的 merge 提交若被 `pre-merge-commit`
  / `prepare-commit-msg` / `commit-msg` 钩子拒绝，git 退出 1 但会保留 `MERGE_HEAD`
  且没有未合并路径（实测 Git 2.55 输出 `Not committing merge; use 'git commit' to complete the merge.`）。
  本 crate 仅在 `list_conflicts` 非空时返回 `Conflict`；无冲突的失败经 trace2 钩子
  检测映射为 `Failed { HookRejected }`（`hook_rejected` 保留钩子输出）。此时仓库仍
  处于 merge 进行中，可显式 `abort_merge`，或修复后 `continue_merge`；再次调用
  `merge_branch` 会得到 `InProgress`。
- **`continue_merge`**：要求恰有 merge 进行中（否则 `NotInProgress` /
  `OperationMismatch`），并拒绝仍存在未解决冲突路径的情况
  （`UnresolvedConflicts { operation: Merge, files }`，不调用 git）。随后执行
  `git -C <repo> merge --continue`，额外设置 `GIT_MERGE_AUTOEDIT=no` 与
  `GIT_EDITOR=true`（实测 Git 2.55 使用自动生成消息 `Merge branch '<target>'` 且
  不打开编辑器）。成功 → `Clean(MergeSuccess { status: MergeCommit, head, stdout })`。
- **`abort_merge`**：要求恰有 merge 进行中，执行 `git merge --abort`，返回
  `AbortOutcome { head, stdout }`；HEAD、分支与工作区恢复到 merge 前状态，`MERGE_HEAD`
  消失。

### rebase（普通）

- **argv**：`rebase_argv(upstream)` 精确产生 `git -C <repo> rebase <upstream>`；
  不传 `--onto` / `--autostash` / `--force` / `--no-verify`，子进程环境固定
  `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`、`GIT_SEQUENCE_EDITOR=true`。
- **操作前保护**：与 merge 相同顺序（revision 校验 → `InProgress` → dirty 检查 →
  `resolve_commit`）。`RebaseOptions { allow_dirty: false }` 为默认；**rebase 一般
  不允许脏工作区**，且即使 `allow_dirty = true`，`git rebase` 自身仍会拒绝
  staged / unstaged 的跟踪文件改动（`cannot rebase: ...`，映射 `Failed { Precondition }`），
  untracked 文件则可能被 git 放行。本 crate 不做 autostash。
- **成功**：`git rebase` 退出 0 → 读回 HEAD → `RebaseResult::Completed(RebaseSuccess { head, stdout })`，
  历史由 git 重放为线性（无 merge commit）。
- **冲突暂停**：退出非零且 `detect_conflict_state` 为 `Rebase`（`rebase-merge/`
  或 `rebase-apply/`）且 `list_conflicts` 非空 → `RebaseResult::Conflict(ConflictInfo)`。
  注意 rebase 下 index stage 2（ours）= 当前 HEAD / upstream，stage 3（theirs）= 被重放的
  提交（与直觉相反，详见 `crates/conflict/README.md`）。冲突路径、stage OID 与
  `rebase_kind` 原样透出。
- **`continue_rebase`**：要求恰有 rebase 进行中且冲突已全部暂存（未解决 →
  `UnresolvedConflicts`，不调用 git）；执行 `git rebase --continue`。若后续提交再次
  冲突，返回 `RebaseResult::Conflict`（可再次解决后继续）；全部完成返回
  `Completed`。若本次 rebase 由 `interactive_rebase` 启动且临时编辑器状态仍在，
  `continue_rebase` 自动沿用同一 `GIT_EDITOR` 脚本（冲突解决后继续处理剩余 todo，
  包括尚未执行的 reword 消息）。
- **`abort_rebase`**：要求恰有 rebase 进行中，执行 `git rebase --abort`，清理交互式
  rebase 临时状态目录，返回 `AbortOutcome { head, stdout }`；分支与工作区恢复。

### 交互式 rebase（todo 编辑 / 拖拽排序的核心层）

`interactive_rebase(base, todo)`（以及 `interactive_rebase_with_options`）把
`Vec<TodoItem>` 的顺序作为最终重放顺序：

| `TodoItem` | write 到 todo 的关键字 | 行为 |
|---|---|---|
| `Pick(oid)` | `pick <oid>` | 保留提交 |
| `Reword(oid, new_message)` | `reword <oid>` | 保留提交并改写提交消息（`GIT_EDITOR` 写入新消息文件） |
| `Squash(oid)` | `squash <oid>` | 并入前一个提交并保留两段消息（git 默认组合消息） |
| `Fixup(oid)` | `fixup <oid>` | 并入前一个提交并丢弃本提交消息 |
| `Drop(oid)` | `drop <oid>` | 删除该提交及其改动 |

实现方式（真实 git CLI，无 mock）：

1. **todo 预检（spawn 前）**：空列表、首项为 `Squash` / `Fixup`（无前驱可合并）、
   `Reword` 消息为空/全空白或含 NUL、todo 中出现重复 oid、base 为空/以 `-` 开头/含
   NUL → `MergeRebaseError::InvalidTodo` 或 `Failed { Precondition }`，不执行 git、
   不创建状态目录、仓库不变。
2. **操作前保护**：与普通 rebase 相同（`InProgress` / `DirtyWorktree`），在创建
   状态目录之前执行，拒绝时不遗留文件。
3. **临时状态目录**：`<engine temp_dir>/bosk-git-write-rebase-<abs gitdir 的哈希>`（默认
   系统 temp 目录；每次 `interactive_rebase` 开始先清除同仓库旧目录），包含：
   - `todo`：按 `TodoItem` 顺序生成的 `<keyword> <oid>` 行（LF，不带 subject）；
   - `seq.sh`：`GIT_SEQUENCE_EDITOR` 脚本，`cat "$BOSK_GIT_WRITE_TODO" > "$1"`
     覆盖 git 的 todo 文件，实现任意重排；
   - `edit.sh`：`GIT_EDITOR` 脚本，读取 `<gitdir>/rebase-merge/done` 最后一行：
     仅当命令为 `reword <oid>` 时把 `messages/<oid>.msg` 写入 git 传入的消息文件；
     其它命令（`squash`、冲突解决后的 `pick`、`fixup` 等）保持消息文件不变；
   - `messages/<oid>.msg`：每个 `Reword` 的新消息原文。
4. **argv 与环境**：argv 为 `git -C <repo> rebase -i <base>`；子进程环境覆盖
   `GIT_SEQUENCE_EDITOR=sh "<seq.sh>"`、`GIT_EDITOR=sh "<edit.sh>"`，并通过
   `BOSK_GIT_WRITE_TODO` / `BOSK_GIT_WRITE_EDITOR_DIR` / `BOSK_GIT_WRITE_GIT_DIR`
   传入状态路径（路径统一正斜杠并 shell 双引号转义）。脚本为固定 ASCII/LF 内容，
   **reword 消息只作为消息文件数据 `cat`，绝不拼进 shell 命令或 todo 行**（测试用
   `$(touch pwned)` / `` `id` `` 消息验证不产生副作用）。
   Windows 上使用 Git for Windows 自带 `sh` 执行脚本（无需可执行位，实测
   `git 2.55.0.windows.3` 通过）。
5. **冲突暂停与跨 continue 状态**：冲突时返回 `RebaseResult::Conflict` 并**保留**
   状态目录；解决并 `git add` 后 `continue_rebase()` 重新注入同一套编辑器环境。
   因为 reword 消息按提交 oid 索引（不依赖编辑器调用次数），即使 Git 在
   `rebase --continue` 提交“冲突解决后的 pick”时也会调用 `GIT_EDITOR`，也不会
   错位消费后续 reword 的消息。rebase 完成、`abort_rebase` 或 rebase 不再进行时
   清理状态目录；`continue_rebase` 应在绑定同一仓库与同一临时目录的引擎上调用
   （默认系统 temp 目录时自然一致）。

交互式 rebase 的语义与限制：

- `Reword` 消息经 git 默认 cleanup（去掉以 `#` 开头的注释行、行尾空白等）；消息为
  空/全空白在 spawn 前拒绝；仅由注释行组成的消息会被 git 清空并导致提交失败
  （未做额外预检，会以 `Failed` 返回，可用 `abort_rebase` 恢复）。
- `Squash` 使用 git 自动组合的提交消息（包含两个提交的消息），本 crate 不覆盖
  合并后的消息编辑（不提供自定义 squash 消息编辑器）；`Fixup` 丢弃第二个提交
  消息；如需修改合并消息中第一段，可对 squash 前的第一个提交使用 `Reword`（第二段
  仍为被 squash 提交的原消息）。
- 仅支持 `Pick / Reword / Squash / Fixup / Drop` 五种动作；不支持 `edit`、`exec`、
  `break`、`label/reset/merge`、`--autosquash`、`--onto`、`--root`、
  `--update-refs`、`--empty=...` 以及 `git rebase --skip` / `--quit` 的显式 API。
- 若重排后某个补丁已在上游应用，git 可能停在 `The previous cherry-pick is now
  empty`（此时 `list_conflicts` 为空）：本 crate 返回
  `Failed { Precondition }`，仓库仍处于 rebase 进行中，可用 `abort_rebase` 恢复，
  或在外部执行 `git rebase --skip` 后再 `continue_rebase`。
- `rebase -i` 使用 git 默认 merge/sequencer 后端；状态目录内的 `edit.sh` 读取
  `rebase-merge/done`，不适用于 `rebase --apply` 后端。

### merge / rebase 错误模型

| `MergeRebaseError` 变体 | `WriteErrorKind` | 说明 |
|---|---|---|
| `DirtyWorktree { status }` | `Precondition` | staged/unstaged/untracked 非空且未 `allow_dirty`；含 `git status --porcelain` 输出 |
| `InProgress { operation, rebase_kind, git_dir }` | `Precondition` | 已有 merge/rebase/cherry-pick/revert 进行中（来自 `conflict::detect_conflict_state`） |
| `NotInProgress { operation }` | `Precondition` | continue/abort 时没有对应操作 |
| `OperationMismatch { requested, detected }` | `Precondition` | 例如 merge 进行中却调用 `continue_rebase` |
| `UnresolvedConflicts { operation, files }` | `Precondition` | index 仍有 unmerged 条目；`files` 来自 `conflict::list_conflicts` |
| `InvalidTodo { reason }` | `Precondition` | 交互式 todo 校验失败（空 / 首项 squash/fixup / reword 空消息或 NUL / 重复 oid） |
| `Failed { error }` | 由内部 `WriteError.kind` 决定 | 无效 revision / `--ff-only` 不可快进 / 空补丁 / 锁冲突（`LockConflict`）/ 钩子拒绝（`HookRejected`）/ spawn（`Spawn`）/ 其它（`Precondition` 或 `Other`） |

`MergeRebaseError::kind()`、`to_write_error()`、`dirty_status()`、`conflict_files()`
提供结构化读取；`impl From<MergeRebaseError> for WriteError`。

### merge / rebase argv 与安全红线

- 所有 argv 均为 `["git", "-C", <repo>, <subcommand>, ...]` 独立参数数组；
  target / upstream / base 作为单个 argv 元素传递，绝不经 shell 拼接。空值、前导
  `-`（如 `--abort`、`--continue`、`-i`）在 spawn 前拒绝；含 `;` / 空格的 revision
  保持单元素且实际执行被 git 按无效 revision 拒绝，不产生任何文件。
- argv 永不含 `--force`、`-f`、`--force-with-lease`、`--no-verify`、`--skip` 或 `+`
  refspec；merge 策略只有默认 / `--no-ff` / `--ff-only`。
- 子进程固定 `GIT_TERMINAL_PROMPT=0`；merge 显式传 `--no-edit`，
  `merge --continue` 设 `GIT_MERGE_AUTOEDIT=no`，其余情况默认
  `GIT_EDITOR=true` / `GIT_SEQUENCE_EDITOR=true`（仅交互式 rebase 由本 crate 的
  固定脚本覆盖，用于编辑 todo 与消息文件，不执行任意用户输入）。
- 不跳过钩子：merge commit 由 git 正常运行 `pre-merge-commit` / `prepare-commit-msg`
  / `commit-msg`（钩子拒绝映射 `HookRejected`）；`git rebase` 内部按 git 自身设计
  不运行 `pre-commit` / `commit-msg`，本 crate 也不额外传 `--no-verify`。

## stash / tag 行为

### stash

- **push argv**：`git -C <repo> stash push [-u] [-m <message>] [-- <paths...>]`；
  `message` 为 `None` 时不传 `-m`，由 git 生成默认 `WIP on <branch>: <oid> <subject>`
  消息；`Some(msg)` 时传单个 `-m <msg>` argv 元素（消息不能为空/全空白或含 NUL，
  否则 spawn 前 `Precondition`）。`paths` 非空时每个 path 是 `--` 之后的独立 argv
  元素（空串/NUL 在 spawn 前拒绝）；实测只 stash 匹配路径的改动，其它路径改动保留。
- **无改动 no-op**：`stash push` 在无本地改动（或指定 pathspec 无改动、或仅有
  untracked 但未传 `-u`）时 git 退出 0、输出 `No local changes to save` 且不创建
  stash；本 crate 对比操作前后的 `git stash list`（长度与 top oid），返回
  `StashPushResult::NoChanges { stdout }`，`refs/stash` 不产生。`-u` 同时收纳
  未跟踪文件（stash 的第三父提交，可用 `stash@{0}^3` 查看）。
- **创建回读**：创建成功时按创建后的 `git stash list` 读回 top 项，返回
  `StashPushOutcome { stash_ref, oid, message, timestamp, stdout }`；`message` 是
  reflog subject（命名 stash 在 git 中显示为 `On <branch>: <msg>`；git 自身会把
  消息里的换行折叠为空格），`timestamp` 是 stash 提交的 committer Unix 秒。
- **list 解析**：`git -C <repo> stash list --format=%H%x00%gd%x00%ct%x00%gs`，
  以 NUL 分隔字段解析为 `StashEntry { stash_ref, index, oid, message, timestamp }`，
  按 git 输出顺序（`stash@{0}` 最新）。空列表返回空 `Vec`；字段数/引用格式/时间
  非法返回 `Failed { Other }` 解析错误，不静默跳过。
- **apply / pop**：`stash_ref` 缺省 `stash@{0}`（显式写入 argv）；空/全空白、前导
  `-`、含 NUL 在 spawn 前拒绝（`Failed { Precondition }`）；先用
  `git rev-parse --verify <ref>^{commit}` 解析目标，缺失返回
  `StashError::NotFound` → `Precondition`（不执行变更命令，trait 路径无事件）。
  - 成功：`StashApplyResult::Applied(StashApplyOutcome)`；`apply` 不删 stash
    （`stash_preserved = true`），`pop` 成功后 drop（`stash_preserved = false`）；
    `stash_preserved` 用操作后 `git stash list` 实际核对而非硬编码。
  - 冲突：命令失败后调用 `conflict::list_conflicts`；非空即返回
    `StashApplyResult::Conflict(StashConflict)`，含冲突路径与 stage 1/2/3 OID、
    `state`（`conflict::detect_conflict_state`；stash 冲突不写 `MERGE_HEAD` 等标记，
    通常为 `None`）、`stash_preserved`（实测 `pop` 冲突后仍为 `true`，stash 保留在
    list 中且 oid 不变）、`exit_code`（通常 `Some(1)`）。实测 Git for Windows 2.55
    把 `CONFLICT`、`The stash entry is kept ...` 写到 **stdout**，stderr 可能为空；
    `WriteOp::StashPop` 的 `WriteError.stderr` 字段保存两路合并输出。
  - 非冲突失败：`list_conflicts` 为空（如工作区本地改动会被覆盖：
    `Your local changes ... would be overwritten`）→ `Failed { Precondition }`，
    保留 git stderr 与原始 stash，不误报 `Conflict`；`index.lock` 等映射
    `LockConflict`（`lock_conflict = true`）。
  - 未解决冲突后仍可显式 `stash_drop` 删除保留的 stash。
- **drop**：`git -C <repo> stash drop <stash_ref>`；同样预解析目标，缺失返回
  `NotFound` → `Precondition`；成功返回 `StashDropOutcome { stash_ref, oid, stdout }`。
- **错误模型**：`StashError::NotFound { stash_ref, stderr }` → `Precondition`；
  `StashError::Failed { error }` 按内部 `WriteError.kind` 映射（spawn 前参数校验 /
  git 前置条件 → `Precondition`，锁 → `LockConflict`，spawn 失败 → `Spawn`，读回
  或其它 → `Other`）。`From<StashError> for WriteError` 的 context 为 `stash` 等。
- **安全**：argv 数组无 shell 拼接；`stash_ref`、message、path 均直接作为独立
  argv；永不传 `--force`；子进程固定 `GIT_TERMINAL_PROMPT=0` / `GIT_EDITOR=true`。
  只读列表/解析使用 `GIT_OPTIONAL_LOCKS=0`。
- **未提供**：`stash show`/详情视图、`stash clear`、`stash branch`、`--patch` /
  `--staged` / `--all` 选项留给后续 issue；UI 列表与详情视图不在本 crate。

### tag

- **create argv**：轻量 `git -C <repo> tag <name> [<target>]`；附注
  `git -C <repo> tag -a <name> -m <message> [<target>]`（显式 API）或
  `git -C <repo> tag -a <name> -F <message_file> [<target>]`（`WriteOp::Tag`）。
  消息作为单个 argv 元素传入（支持多行与 `$()`/反引号字面量，不经 shell）；实测
  git 在对象中为消息补一个结尾换行。`tag` 消息空/全空白、NUL、轻量带消息、
  `WriteOp::Tag` 缺 `message_file` 或文件不可读/为空均在 spawn 前拒绝
  （`EmptyMessage` / `Failed { Precondition }`），绝不打开编辑器。
- **名称校验**：空名、前导 `-`、NUL/换行在 spawn 前拒绝；其余先用
  `git check-ref-format refs/tags/<name>` 预检（退出码 1 → `TagError::InvalidName`
  → `Precondition`，locale 无关；其它非零且带输出视为命令失败），再由 `git tag`
  兜底校验（stderr `not a valid tag name` 也映射 `InvalidName`）。非法名不创建 tag、
  不发事件。`target: Option<Oid>` 指向不存在的对象时轻量/附注均被 git 拒绝
  （`nonexistent object` / `bad object type` 等映射 `Failed { Precondition }`）。
- **已存在**：git stderr `already exists` → `TagError::AlreadyExists { name, stderr }`
  → `Precondition`；绝不覆盖、永不 force，已有 tag 保持不变。
- **创建回读**：成功后 `git rev-parse --verify refs/tags/<name>` 读回 `oid`；附注
  tag 另外 `git rev-parse --verify refs/tags/<name>^{}` 读回 peeled 目标；读回失败
  返回 `Failed { Other }` 并说明 tag 可能已创建，不静默吞掉。
- **delete_tag**：`git -C <repo> tag -d <name>`；名称预检同上；不存在的 tag
  （stderr `tag '<name>' not found`）→ `TagError::NotFound` → `Precondition`；
  stdout 保留 git 的 `Deleted tag '<name>' (was <short-oid>)`；锁冲突 →
  `Failed { LockConflict }`。
- **push_tag**：`git -C <repo> push <remote> <name>`（显式调用；remote 与 tag 名
  为空/前导 `-`/含 NUL 在 spawn 前拒绝）。argv 永不含 `--force` / `-f` /
  `--force-with-lease` / `+`；远端已有同名 tag 指向不同对象时被 git 拒绝并映射
  `Failed { Remote }`，远端引用保持不变（测试实测）。本地 tag 不存在
  （`src refspec ... does not match any`）→ `NotFound` → `Precondition`；未知
  remote / 网络 / 远端拒绝 → `Failed { Remote }`；锁冲突 → `LockConflict`。
  子进程固定 `GIT_TERMINAL_PROMPT=0`。
- **delete_remote_tag**：显式 `git -C <repo> push <remote> --delete refs/tags/<name>`；
  同样校验 remote 与 tag 名、永不 force；远端不存在该 tag 时 git 仅打印 warning
  并退出 0，本 API 按幂等成功返回；本地 tag 不受影响；失败按 lock / Precondition /
  Remote 映射。
- **list_tags**：`git -C <repo> for-each-ref --sort=refname --format=... refs/tags`，
  NUL 分隔字段解析为 `TagEntry { name, refname, oid, object_type, annotated,
  peeled_oid, tagger_name, tagger_email, tagger_time }`：
  - 轻量 tag：`object_type = "commit"`、`annotated = false`、`peeled_oid = None`、
    tagger 字段均为 `None`、`oid` 即目标提交；
  - 附注 tag：`object_type = "tag"`、`annotated = true`、`peeled_oid = Some(<目标>)`、
    `tagger_name` / `tagger_email`（去掉尖括号）/ `tagger_time`（Unix 秒，来自
    `%(taggerdate:unix)`）；
  - 不包含 tag 消息正文；按 refname 排序；`TagEntry::target_oid()` 对附注取
    `peeled_oid`，对轻量取 `oid`。
- **错误模型**：`TagError::{AlreadyExists, InvalidName, NotFound, EmptyMessage,
  SignedTagRequiresAnnotation}` 均映射 `Precondition`；`SigningFailed { error, .. }` 与
  `Failed { error }` 保留内部 `WriteError.kind`（`LockConflict` / `Remote` /
  `Precondition` / `Spawn` / `Other`）。`From<TagError> for WriteError` 供 trait 路径映射。
- **未提供**：tag 重命名、tag 消息编辑（`-e`）、tag 详情视图与 UI 列表留给后续
  issue；`WriteOp::Tag` 写入使用 `-F`，显式 API 使用 `-m`。`CreateTagRequest::with_sign(false)`
  不强制传 `--no-sign`，附注 tag 仍可能被用户 `tag.gpgsign=true` 自动签名（同上）。

## 钩子 / 模板实测固化（真实 git fixture 仓库，不 mock）

实测环境：Windows，`git version 2.55.0.windows.3`，`rustc 1.101.0`。以下行为均由
`crates/git-write/tests/commit_e2e.rs` 在临时真实仓库断言，并在提交路径上固化。

### 1. `prepare-commit-msg`

- `-F <file>` 下被调用，参数实测：`$1 = .git/COMMIT_EDITMSG`、
  `$2 = message`、`$3 = ""`（`git commit --amend -F <file>` **同样**是 `message`）。
- 钩子直接改写 `$1` 指向的消息文件；改写后的内容成为最终提交信息，
  `CommitOutcome.final_message` 读回的就是钩子改写后的版本（不是用户原稿）。
- 钩子 stdout / stderr 被 git 汇总到自身 stderr；退出非零会中止提交。
- 配置了 `commit.template` 时，`-F` 下 `$2` 仍是 `message`，不是 `template`。

### 2. `commit-msg` 拒绝

- `commit-msg` 退出非零（实测 exit 7 与 exit 1）→ 提交失败，git 进程退出码为 1；
  `HEAD` 不变、暂存内容保持暂存（`M  a.txt` 仍在 index）。
- 钩子写往 stdout 与 stderr 的内容都会出现在 git 的 stderr；本 crate 合并捕获两路为
  `CommitError::Rejected.hook_output`，`draft` 为用户原稿逐字节保留。
- 静默拒绝（钩子不输出任何内容、`exit 1`）时 git stdout/stderr 均为空，单凭文本无法
  识别来源；本 crate 在提交子进程上启用临时 `GIT_TRACE2_EVENT` 文件，从
  `child_start(child_class=hook, hook_name)` / `child_exit(code)` 精确判定钩子拒绝
  （即使无任何输出也分类为 `HookRejected`）。trace2 不可用时退回 stderr 文本模式
  匹配（`hook exited with code` / `hook failed` / `*-commit-msg hook` 等）。
- Git 2.55 实测在钩子拒绝时不再额外打印 "hook exited with code" 行；未被钩子拦截的
  失败（无暂存改动等）走 `Precondition`，不会被误报为钩子拒绝。

### 3. `commit.template`

- `commit.template` 已配置（含 `TEMPLATE-SUBJECT` / `TEMPLATE-BODY` / 注释行）时：
  - `-F <file>`：**完全忽略模板**，最终消息只有 `-F` 文件内容；
  - `-m <msg>`：**同样忽略模板**，最终消息只有 `-m` 内容；
  - 两者都不启动编辑器，`prepare-commit-msg` 的 `$2` 都是 `message`。
- 差异仅在传参：`-F` 从文件读取完整消息，`-m` 由命令行参数给消息；实测两者在
  非编辑器路径下默认 cleanup（whitespace）都保留 `#` 开头行，模板都被忽略，钩子
  `source` 都是 `message`。
- 对照路径：不带 `-F`/`-m` 时 git 启动编辑器，模板内容（含 `#` 注释提示）被写入
  `COMMIT_EDITMSG`；编辑器改写后注释行被清理、其余模板/编辑内容进入提交。本 crate
  永不进入该路径（`-F` 必传 + `GIT_EDITOR=true` / `core.editor=true`）。

### 4. Amend

- `git commit --amend -F <file>`：生成新 oid（替换原提交，不新增提交数）；无暂存改动
  时仅改写消息，有暂存改动时并入新 tree；作者姓名 / 邮箱 / 作者时间原样保留，
  committer 时间更新。
- amend 与钩子交互：`prepare-commit-msg` 收到 `$2 = message`，可改写 amend 消息；
  `commit-msg` 同样会运行并可否决 amend；`final_message` 为钩子处理后的最终消息。
- 无改动普通提交失败（`Precondition`）；`--allow-empty` 成功创建空提交；
  amend 无需 `--allow-empty`（默认允许同 tree 改写消息）。

## 测试与验证

真实临时 git 仓库（无 mock）：

- `crates/git-write/tests/commit_e2e.rs`（15 项）：普通提交（内容 / 作者 / 多行 UTF-8
  消息 / `cat-file` 读回）、`WriteOp::Commit` 的 `plan` 与 `Command`/`CommandDone`
  事件一致且不删除调用方消息文件；amend 仅改消息 / 追加暂存改动（作者保留、单提交、
  tree 更新）；amend 下 `prepare-commit-msg` 改写与 `commit-msg` 改写 / 拒绝；
  无改动失败保留草稿 + `--allow-empty` 成功；`index.lock` → `LockConflict`；
  `prepare-commit-msg` 改写、`commit-msg` 拒绝（含 stdout/stderr 捕获、HEAD/index
  不变、草稿保留）、静默拒绝 trace2 识别、`pre-commit` 拒绝与默认运行；
  `commit.template` 在 `-F` / `-m` 下被忽略，仅编辑器路径生效；不调用编辑器与环境
  注入、临时文件清理；所有 flag 组合 argv 永不含 `--no-verify` / `-m` / `--message`；
  `WriteOp::Stage` / `WriteOp::Unstage` 已实现并校验 plan/run/事件。
- `crates/git-write/tests/branch_e2e.rs`（10 项）：
  - 从 commit oid 与真实 bare 远端 `origin/remote-feature` tip 创建分支，并 checkout
    后者创建的本地分支；`WriteOp::CreateBranch` 的 `plan` / 事件 / 结果一致；
  - 创建分支的已存在、非法名、非法起点、前导 `-` 校验与 `.lock` 冲突映射；
  - 重命名非当前 / 当前分支、目标已存在、源不存在、非法新名；
  - 本地删除：已合并 `-d` 成功、未合并 `-d` → `NotMerged`、`force=true` `-D` 成功、
    删除当前分支（`-d`/`-D` 均 `CurrentBranch`）、不存在分支错误；
  - 远端删除：真实 bare 远端建/删 `refs/heads/topic`，精确断言
    `push origin --delete topic`、无 force；删已不存在远端分支 → `Precondition`，
    未知 remote → `Remote`；
  - checkout 本地分支、`WriteOp::CheckoutBranch` 的 `plan`/事件/`new_head`；
    detached HEAD `checkout_commit` 的 `head` / `branch=None` / `detached=true` /
    `detached_notice` 与写回主分支；不存在的 oid 错误；
  - 脏工作区保护：staged / unstaged / untracked 三态默认均 `DirtyWorktree` 且 HEAD
    不变、trait 路径无事件；`allow_dirty=true` 时 git 允许的非冲突改动随切换保留；
    untracked 与目标分支文件冲突时即使 `allow_dirty=true` 仍被 git 拒绝
    （`would be overwritten`，HEAD/文件不变）；detached checkout 同样受脏保护；
  - linked worktree 占用：checkout 与删除（`-d`/`-D`）均返回 `WorktreeOccupied` 且含
    占用路径；`allow_dirty` 不能绕过；当前 worktree 自身分支不算冲突；
  - argv 精确断言：所有 `WriteOp` plan、直接 API 的 rename / detached / remote delete
    argv；全部不含 `--force` / `-f` / `--no-verify` / `+` refspec；含分号的非法名称
    保持单个 argv 元素且实际执行不产生 shell 文件。
- `crates/git-write/tests/stage_e2e.rs`（10 项，issue #112 核心，真实临时仓库）：
  修改/untracked/删除的单文件与路径集暂存（断言 cached `--name-status` 与未列出文件
  不动）、目录路径暂存、rename（旧+新路径 → `R100`）、`stage_all` 忽略 `.gitignore`；
  取消暂存保留工作区改动（修改/新增/删除）、staged 删除与 rename 取消暂存、
  `unstage_all` 幂等；unborn HEAD 下 `stage_paths` / `unstage_paths` / `unstage_all`
  及未匹配路径拒绝（索引不变）、unborn `WriteOp::Unstage` plan/事件使用 `reset -q --`
  回退；路径校验（不存在、仓库外绝对/相对路径、ignored 永不 force、空列表/空路径/
  pathspec magic、`-dash.txt`、仓库内绝对路径、含空格/分号文件名、未列出文件不动）；
  `index.lock` 阻断全部四个 API 与 `WriteOp::Stage/Unstage`（无事件、index 字节不变）
  且 `retry_on_lock` 释放后成功/耗尽；`WriteOp` plan/run/事件与全部 argv 精确断言
  （`--` 分隔、无 shell 拼接、无 force）。
- `crates/git-write/src/{branch.rs,git.rs,stage.rs,stash.rs,tag.rs}` 共 16 项单元测试：
  worktree porcelain 解析、`BranchStart` argv 格式化、trace2 钩子解析、commit
  object 消息提取、stash list / tag for-each-ref 输出解析（含空列表与畸形字段拒绝）、
  Stage/Unstage argv 精确格式（`--` / unborn 回退）与非法路径列表拒绝等。
- `crates/git-write/tests/merge_rebase_e2e.rs`（17 项）：
  - merge：快进（`FastForward`、单父、文件内容）、`--no-ff` 即使可快进也创建
    merge commit（双父、`core.editor=false` 证明不启动编辑器）、历史分叉默认 merge
    commit、up-to-date（HEAD 与提交数不变）、`--ff-only` 不可快进拒绝且仓库不变；
  - merge 冲突：`Conflict` + `ConflictState(Merge)` + `list_conflicts` 文件与
    stage base/ours/theirs blob OID、`MERGE_HEAD` 存在；未解决时 `continue_merge`
    → `UnresolvedConflicts` 且不改状态；`conflict::apply_resolution` 落盘 +
    `stage_resolved` 后仍进行中；显式 `continue_merge` 完成（双父 merge commit、
    解决内容入树、`MERGE_HEAD` 消失）；`abort_merge` 恢复 HEAD/文件/干净工作区；
  - merge 钩子拒绝（`--no-ff` + `commit-msg` exit 7）→ `HookRejected` 含钩子输出、
    `MERGE_HEAD` 保留但无冲突文件（不误报 `Conflict`）、`abort_merge` 可恢复；
  - rebase：普通 rebase 线性历史（提交顺序/内容/单父/无 merge commit）；冲突暂停
    三路径（暂停 → `continue_rebase` 完成、暂停 → `abort_rebase` 恢复分支与内容、
    未解决冲突时 `continue_rebase` 拒绝）；rebase 下 stage 2=main、stage 3=feature
    的 blob OID 语义；连续两次冲突（resolve+continue 再次 `Conflict` 后完成）；
  - 操作前保护：dirty 三态（staged/unstaged/untracked）分别拒绝 merge 与 rebase
    且仓库状态不变；`allow_dirty=true` 时 merge 放行非冲突 untracked、rebase 仍被
    git 自身拒绝 unstaged 改动；进行中的 merge / rebase / cherry-pick 均返回
    `InProgress`（含 `operation` / `rebase_kind` / `git_dir`）并拒绝 merge、rebase
    与 interactive rebase；
  - `continue_merge` / `abort_merge` / `continue_rebase` / `abort_rebase` 在无操作时
    `NotInProgress`、跨类型时 `OperationMismatch`；
  - argv 精确断言：merge 三策略、rebase、interactive、continue/abort 全部 argv；
    均以 `git -C <repo>` 开头、不含 `--force`/`-f`/`--force-with-lease`/`--no-verify`/
    `--skip`/`+` 与 shell 元字符；`feature; touch pwned` 保持单元素且不产生文件；
    前导 `-` revision 在 spawn 前拒绝。
- `crates/git-write/tests/interactive_rebase_e2e.rs`（10 项）：
  - 重排提交顺序（D,B,C）验证最终 `git log` 顺序、每步树内容与文件内容；
  - reword 改消息（含 `$(touch pwned)` / `` `id` `` 不被 shell 求值，`core.editor=false`
    证明使用本 crate 的 `GIT_EDITOR` 脚本）；
  - squash 合并并保留两段消息、fixup 合并并丢弃第二段消息、drop 删除提交及其文件；
  - 混合操作（reword 提前 + pick + squash + drop）同时验证编辑器动作对应关系；
  - 交互式 rebase 冲突暂停（`Conflict` + 状态目录保留）→ 用 conflict crate 解决并
    stage → `continue_rebase` 完成，且冲突后仍有待执行 reword 时消息仍正确写入
    （跨 continue 保留 reword 状态），完成后清理状态目录；
  - 交互式 rebase 冲突暂停 → `abort_rebase` 恢复原分支/HEAD/内容并清理状态目录，
    之后 `continue_rebase` 返回 `NotInProgress`；
  - todo 校验：空列表、首项 squash/fixup、reword 空/全空白/含 NUL、重复 oid、空
    base → `InvalidTodo` / `Precondition`，不改变仓库且不遗留状态目录；
  - 脏工作区拒绝 interactive rebase 且不遗留状态目录。
- `crates/git-write/tests/stash_e2e.rs`（12 项）：
  - `stash_push` 命名创建 + `stash_list` 字段（ref / index / oid / message / timestamp）；
  - 默认 `WIP on main: ...` 消息、`-u` 收纳 untracked（含 `stash@{0}^3` 第三父提交验证）、
    不传 `-u` 仅 untracked 不创建；无本地改动 / 指定 pathspec 无改动 → `NoChanges`
    （stdout `No local changes to save`，`refs/stash` 不存在）；`paths` 只 stash 匹配路径；
  - 多 stash 顺序、ref/index/message/time 与 `git rev-parse stash@{n}` 一致；
  - `stash_apply` 保留 stash、`stash_pop` 成功 drop、显式 `stash@{1}` 与缺省 `stash@{0}`、
    空列表 `NotFound`；`stash_apply` 脏工作区被覆盖失败 → `Precondition` 且 stash 保留、
    无冲突条目；
  - `stash_pop` 冲突：stash 仍在 list（oid 不变）、`stash_preserved=true`、冲突文件/三 stage
    OID、`ls-files -u` 3 行、`UU a.txt` 与工作区冲突标记、`state=None`、`exit_code=Some(1)`、
    输出含 `CONFLICT` / `stash entry is kept`；`stash_apply` 冲突同样保留 stash；冲突后
    drop 仍成功；
  - 缺失/非法 stash_ref（空、前导 `-`、NUL）与空消息/空 path 映射 `Precondition`；
    `index.lock` → `LockConflict`；drop 返回 oid 且列表清空；
  - `WriteOp::Stash` / `WriteOp::StashPop` 的 plan 精确 argv、`Command`/`CommandDone`
    事件、无改动 no-op、缺省 ref 显式 `stash@{0}`、冲突映射
    `WriteErrorKind::Conflict`（消息含 `stash preserved` 与路径）且只发 `Command` 事件、
    缺失 ref 无事件；argv 永不含 force / `--no-verify` / `+` / shell 拼接。
- `crates/git-write/tests/tag_e2e.rs`（6 项）：
  - 轻量 tag（默认 HEAD 与指定 target commit）、附注 tag（指定 target、单行消息、多行 +
    `$()`/反引号字面量不产生 shell 文件）；tag 对象类型 `commit`/`tag`、`peeled` 目标、
    `cat-file tag` 消息正文与尾部换行；
  - 已存在 tag → `TagError::AlreadyExists`（`Precondition`，原 tag 不变）；非法名
    （空 / 前导 `-` / 空格 / `..` / `.lock` / `@{}` / 含 `;`）→ `InvalidName` 且不建 tag；
    附注空/全空白/换行/None 消息 → `EmptyMessage`；轻量带消息、NUL 消息、不存在的 target
    对象 → `Failed { Precondition }`；删除不存在 tag → `NotFound`（stderr 含 `not found`）；
    删除存在 tag 输出 `Deleted tag` 且 ref 消失；
  - `list_tags`：空列表、轻量/附注字段、`annotated`、`peeled_oid`、tagger 姓名/邮箱
    （去尖括号）/时间与 `for-each-ref %(taggerdate:unix)` 一致、按 refname 排序；
  - 真实 bare 远端：`push_tag` 推送附注/轻量 tag 后远端 ref 与 peeled 正确；push 不存在的
    本地 tag → `NotFound`；未知 remote → `Remote`；远端已有同名 tag 指向不同对象时拒绝
    覆盖（`Remote`）且远端保持不变（证明永不 force）；`delete_remote_tag` 删除远端 tag
    不改本地 tag、远端已无该 tag 时幂等成功；
  - `WriteOp::Tag` 轻量/附注（`-F <message_file>`）plan 精确 argv、`Command`/`CommandDone`
    事件、消息正文、调用方消息文件不删除；轻量带 `message_file`、附注缺/空白/不存在
    `message_file` 均 spawn 前 `Precondition` 且无事件；重复 tag 经 trait 映射
    `Precondition`（只发 `Command`）、非法名无事件；
  - argv 精确断言：所有 create/delete/push/delete_remote argv、`refs/tags/<name>` 单元素、
    多行消息单元素、消息/路径含空格单元素、含分号 tag 名单元素且不产生 shell 文件；
    全部不含 `--force` / `--force-with-lease` / `--no-verify` / `+` / shell 调用；
    remote 前导 `-` 预检拒绝。
- `crates/git-write/tests/write_safety_e2e.rs`（10 项，issue #31 故障注入）：
  index.lock 阻断全部已实现写操作并保留路径/建议/状态、linked worktree gitdir
  解析、`retry_on_lock` 释放后成功/耗尽/非锁不重试、显式
  `remove_stale_index_lock`、权限拒绝（Windows ACL·只读属性 / Unix chmod）不损坏
  且恢复后可写、hook 拒绝/签名失败不损坏、进程中途 kill 后 `git status`/`git fsck
  --no-progress`/`ls-files`/HEAD/工作区正常；磁盘满未做真实注入（见「写操作安全」
  一节，未用 mock 冒充）。
- `crates/git-write/tests/reflog_e2e.rs`（10 项，issue #30 核心，真实临时仓库）：
  commit / reset / checkout / 分支 reflog 列表条目数、`HEAD@{n}` 排序、old→new、
  action（commit / reset / checkout / branch）、message、subject、author（Alice）与
  committer（Bosk Tester）字段、`%gD` 显式分支前缀；`reflog_show` 单条与列表一致；
  端到端 selector（`HEAD@{1}`）与 oid 恢复到 commit B/C/A 后 HEAD、文件内容、文件
  增删与 clean status 验证；`--soft` / `--mixed` / `--hard` argv 与工作区行为；
  DirtyWorktree（unstaged / staged / untracked / soft·mixed）与 `allow_dirty=true`
  放行（含覆盖冲突 untracked 文件）；未出生分支、过期空 reflog、未知 ref、无效
  selector/oid、前导 `-`/NUL 输入；argv 精确断言（无 force/无 shell 拼接、恶意
  selector 单元素且不产生 pwned 文件）；`index.lock` 预检 / `retry_on_lock` 耗尽与
  释放后成功。
- `crates/git-write/src/reflog.rs` 新增 9 项单元测试：NUL 字段解析与畸形行拒绝、
  selector 拆解/越界、action 基词解析（`commit (initial)` / `rebase (finish)` 等）、
  `ResetMode` 标志与禁用参数断言、`reflog_list_argv` 单元素 ref、`moves_ref`、
  空/缺失 reflog 错误标记分类（`only has 0 entries` 视为空列表，未出生/未知 ref 归
  `RefNotFound`）。

验证命令（本机 Windows，结果见 PR 描述）：

```sh
cargo +1.99.1 fmt -p git-write -- --check
cargo test -p git-write
cargo clippy -p git-write --all-targets -- -D warnings
cargo build --release -p git-write
```

本机环境备注：系统级 Git 配置为 `core.autocrlf=true`，而既有
`crates/git-engine/tests/remote_e2e.rs` 的 3 项 pull 断言直接读取工作区并期望 LF；
裸环境跑 `cargo test -p git-engine` 会因该既有夹具得到 CRLF 而失败，设
`GIT_CONFIG_NOSYSTEM=1` 后 `git-engine` 全部 84 项（30+11+10+22+6+4+1 doctest）
通过。本 crate 未改动 `crates/git-engine`；`cargo test -p git-write` 在裸环境全绿
（因为自有夹具显式设置 `core.autocrlf=false`）。

## 未验证 / 后续

- 本机（Windows）真机实测，包括 linked worktree 路径冲突与交互式 rebase；Linux
  （ubuntu-latest）与 macOS（macos-latest）经 CI `cargo test --workspace` 在真实
  git 临时仓库上跑通全部 merge / rebase / 交互式 rebase 测试（含 `sh "<script>"`
  编辑器路径），但未在 Unix 真机上人工验证桌面交互、钩子可执行位 / 临时文件 0600 /
  trace2 细项；未验证 bash/dash 之外的 `sh` 实现。
- 本机仅 Git for Windows 2.55.0.windows.3 实测；CI 的 Linux / macOS 已用其自带 GNU
  git 跑通测试，但未系统验证其它 GNU git 版本与非英文 locale。`NotMerged` 依靠 git
  stderr 的 `not fully merged` 英文提示；非英文 locale 下会退化为 `Precondition`
  通用错误但仍保留原始 stderr，不会误删分支。
- merge/rebase 错误分类依赖 git 英文 stderr 关键字（`not possible to fast-forward`、
  `cannot rebase` 等）；非英文 locale 下未识别关键字退化为 `WriteErrorKind::Other`，
  但 `Conflict` / `UnresolvedConflicts` / `InProgress` / `DirtyWorktree` 与钩子拒绝
  （trace2）不依赖文本。未验证非英文 locale、GNU git 非 2.55 下 `merge --continue`
  的自动消息与钩子行为。
- 交互式 rebase 未验证：仅注释行 reword 消息的 git cleanup 失败路径（未实测）、
  重排导致 `previous cherry-pick is now empty` 时的 `Failed` 分支（逻辑上保留
  rebase 状态并需 `abort_rebase` 或外部 `git rebase --skip`，未纳入测试）、
  大量提交/超大消息性能。
- 未验证通过 HTTPS/SSH 真实网络删除远端分支、凭据助手交互、服务端分支保护/pre-receive
  钩子拒绝；本 crate 的远端删除测试使用本地 bare 远端真实 `git push --delete`。
- dirty 保护只做「全部干净才默认放行」的保守策略，不区分忽略文件；`git status`
  默认规则（含 submodule 状态）之外的 `status.showUntrackedFiles` 已被显式参数覆盖。
- 本机工具链 `rustc 1.101.0` 的 stable 缺 `cargo-fmt`，fmt 检查/格式化使用
  `cargo +1.99.1 fmt`；CI 使用其锁定工具链。
- 自定义 author/committer、`-m` 多段消息、交互式编辑器路径不在本 crate 范围。
  GPG/SSH 签名核心（单次 `-S` / `--no-gpg-sign`、签名附注 tag、失败分类）已在
  #69 接入；密钥发现、git config 计划/应用与本地验证在 `crates/signing`；签名
  UI、GitHub 公钥上传与 Verified 徽标拆分到后续独立 issue。
- 提交面板 UI、分支菜单 / 分支树 UI（`crates/ui-workbench`）按任务范围拆分到后续独立
  issue，未改动。
- 交互式 rebase 拖拽排序 UI（`crates/ui-workbench`）与 merge/rebase 入口 UI 按任务范围
  拆分到后续 UI issue，未改动 `crates/ui-workbench` / `crates/github`。
- issue #28 stash/tag 本机（Windows，rustc 1.101.0，git 2.55.0.windows.3）真机测试全绿；
  未在 Unix 真机人工验证，Linux/macOS 由 CI workspace 测试在真实 git 临时仓库上覆盖
  （结果以 PR checks 为准）。`stash list` / `for-each-ref` 的 NUL 分隔格式在 GNU git
  旧版本上的行为未单独验证；未验证非英文 locale 下 stash 前置条件与 tag
  `AlreadyExists`/`NotFound`/远端推送的英文 stderr 关键字（`InvalidName` 由
  `check-ref-format` 退出码判定，不依赖英文；stash `NotFound` 由 `rev-parse` 退出码判定）。
- stash 未验证：untracked 文件冲突（stash 含未跟踪文件而工作区已有同名不同内容文件）的
  apply/pop 行为与错误映射；`-u` 与 `-- <paths>` 组合的所有边界；`stash pop` 冲突后
  `stash_ref` 非 `stash@{0}`（如 `stash@{2}`）的保留判定（按 oid 核对，逻辑同样适用但未
  单独测试）；`stash_show`/详情、`stash clear`、`--patch` / `--staged` / `--all` 未实现
  （见上）。`stash push -m` 多行消息会被 git 自行折叠为空格（仅探针观察，未作断言）。
- tag 未验证：`-u <keyid>` 显式指定签名 key 未提供；`tag.gpgsign` 自动签名交互已在
  `crates/signing` 真实仓库测试中观察到（附注 tag 自动签名、轻量 tag 因无消息失败），
  但本 crate 的 `WriteOp::Tag` / `CreateTagRequest` 在 `tag.gpgsign=true` 下的每种
  组合未逐一断言；`push_tag` 使用裸 `<name>` refspec（按任务要求），当本地分支与 tag
  同名时 git 的解析行为未测（`delete_remote_tag` 显式使用 `refs/tags/<name>`）；
  HTTPS/SSH 真实远端推送/删除与凭据助手交互、远端服务端 tag 保护/pre-receive 钩子拒绝
  仅通过本地 bare 远端实测，未验证网络远端；非英文 locale 下 `AlreadyExists`/
  `NotFound`/远端失败可能退化为通用 `Failed`（保留原始 stderr，不会误覆盖/误 force）；
  `list_tags` 不返回 tag 消息正文，嵌套附注 tag 的 `peeled_oid` 未单独验证。
- stash/tag 的列表与详情视图 UI 按任务范围拆分到后续 UI issue，未改动
  `crates/ui-workbench` / `crates/github`。
- reflog（#30 核心）本机（Windows，git 2.55.0.windows.3，rustc 1.101.0）真实临时
  仓库测试通过（列表 / 单条 / 端到端 reset / 脏保护 / 过期空 reflog / 无效输入 /
  argv / lock 预检与重试）；未在 Unix 真机人工验证，Linux/macOS 由 CI workspace
  测试在真实 git 临时仓库上覆盖（结果以 PR checks 为准）。`old_oid` 的原始日志
  只读解析依赖 `<git-path>/logs/<ref>` 路径与行格式（git 稳定格式；SHA-1/SHA-256
  40/64 位均接受），读取失败时退化为 `new_oid` 链（部分过期的 reflog 最旧条目
  old oid 在退化路径下不精确，未单独构造「部分过期 + 文件不可读」测试）；未验证
  GNU git 旧版本与 `GIT_COMMON_DIR` 特殊布局下的 logs 路径；未验证非英文 locale
  下 `RefNotFound` 的英文关键字识别（未识别时退化为通用 `Precondition` 错误并保留
  原始 stderr，不会误改仓库）。未验证相对日期 selector（`HEAD@{yesterday}`，本
  crate 仅接受数字 `<ref>@{<n>}`）；未验证 `git reset --hard` 覆盖复杂未跟踪目录/
  嵌套工作树/子模块的场景（仅验证了与目标树同名的未跟踪文件被覆盖及普通 untracked
  保留）。reflog 视图入口 UI（Commit Graph/侧栏）按任务范围拆分到后续 UI issue，
  未改动 `crates/ui-workbench` / `crates/github`。
- 签名（#69 核心）本机（Windows，git 2.55.0.windows.3，GnuPG 2.4.9，OpenSSH ssh-keygen）
  真实 SSH 签名（`-S` / `-s`、`commit.gpgsign`、单次覆盖、`git verify-commit` /
  `verify-tag`、allowed_signers）全部实测通过；GPG 真实签名与验证在
  `crates/signing/tests/signing_e2e.rs` 用临时 GNUPGHOME 实测通过。签名失败分类
  依赖英文 git/gpg stderr 关键字（非英文 locale 下可能退化为通用 `Other`，仍不降级）；
  本机没有交互式 pinentry/硬件 key/ssh-agent 场景与 key 过期/吊销真实签名测试，
  `KeyExpired` / `PinentryCancelled` 仅经输出 fixture 单测。GitHub 公钥上传与
  Verified API 拆到后续 issue，未验证。
- 写操作安全（#31）本机（Windows，git 2.55.0.windows.3，rustc 1.101.0）真实故障
  注入通过：index.lock 全写操作阻断、linked worktree gitdir 解析、`retry_on_lock`、
  显式 `remove_stale_index_lock`、Windows `icacls` 权限拒绝、hook 拒绝、签名失败、
  `pre-commit` 挂起期间 kill 进程树；权限拒绝的 Unix `chmod 0555` 分支与中途 kill 的
  Unix 进程组分支已按 CI（ubuntu-latest / macos-latest）编译设计但本机未实跑（本机
  Windows 无 `/proc`/Unix 权限路径）；**未做真磁盘满（ENOSPC）注入**，未验证只读挂载、
  配额或 ENOSPC wrapper，也未验证非英文 locale 下权限/锁冲突 stderr 关键字
  （未识别时权限失败仍保留原始 stderr，锁冲突另有独立 lock 文件存在性预检兜底）。
  `WriteOp::Stage` / `WriteOp::Unstage` 在 #112 核心部分实现后已纳入 stage_e2e 的锁
  预检与 `retry_on_lock` 测试；其它 crate（`git-engine` / `conflict` /
  `signing` / `ui-workbench` / `github`）与 `docs/`、根 `Cargo.toml`、`LICENSE` 未改动。
- Stage / Unstage（#112 核心部分）本机（Windows，git 2.55.0.windows.3，rustc 1.101.0）
  真实临时仓库测试通过（stage 修改/untracked/删除/rename/目录/all、unstage 保留
  工作区、staged 删除/rename、unstage_all、unborn HEAD、路径校验、lock 预检与
  `retry_on_lock`、argv 精确断言）；未在 Unix 真机人工验证，Linux/macOS 由 CI
  workspace / git-write 测试在真实 git 临时仓库上覆盖（结果以 PR checks 为准）。
  未验证：Git < 2.23 下 `git restore` 缺失时已出生 HEAD 的自动回退（当前未实现自动
  回退，按文档要求 Git 2.23+）；Git < 1.8.3 的 unborn `git reset` 行为；非英文
  locale 下 pathspec / ignored 英文 stderr 关键字（未识别时退化为通用 `Other` 错误并
  保留原始 stderr，不会 force 或误改工作区）；子模块内部变化与 `.gitignore` 负向
  规则（`!pattern`）边界；路径名含制表符/换行等极端字符（仅实测空格、分号、前导
  `-`、仓库内绝对路径）。Status 面板每行/分组暂存与取消暂存 UI（#112 UI 部分）与
  其它 UI/`crates/github` 按任务范围拆分到后续 issue，未改动。
