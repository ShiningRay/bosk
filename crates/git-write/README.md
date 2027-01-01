# git-write — Bosk 提交 / Amend、分支管理与 merge / rebase 写路径执行器（#24 / #25 / #26 核心部分）

对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」、GitHub issue #24、
issue #25 与 issue #26 的核心 crate。只做写路径执行器：提交面板、分支菜单与
交互式 rebase 拖拽排序 UI 拆为后续独立 issue；本 crate 不改 `crates/git-engine`、
`crates/ui-workbench`、`crates/github`、根 `Cargo.toml`、`docs/`、`LICENSE`。

依赖：仅 workspace 内 `git-engine` 与 `conflict`（均为 path），**零新增第三方依赖**。
全部写操作走系统 `git` CLI 子进程、argv 数组传参，绝不拼 shell 字符串。

## 能力与 API

### 提交 / Amend（issue #24）

| 能力 | API |
|---|---|
| 构造引擎（绑定仓库；可指定临时目录） | `GitCliWriteEngine::new(repo)` / `.with_temp_dir(dir)` |
| 普通提交 / amend / `--allow-empty` | `GitCliWriteEngine::commit(CommitRequest)` → `CommitOutcome { oid, final_message }` |
| 精确 argv（供日志 / dry-run / 测试） | `GitCliWriteEngine::commit_argv(message_file, amend, allow_empty)` |
| 失败保留原稿 | `CommitError::Rejected { hook_output, draft }` / `CommitError::Failed { error, draft }` |
| 映射到 `WriteErrorKind` | `impl From<CommitError> for WriteError`、`CommitError::kind() / draft() / hook_output() / to_write_error()` |

`CommitRequest` 字段：`message`（原稿）、`amend`、`allow_empty`；自定义 author 与
GPG/SSH 签名留给后续 #69。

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
  经上述显式 API 调用；`Stage` / `Unstage` / `Stash` / `StashPop` / `Tag` 仍返回
  `WriteErrorKind::Other` + `"not implemented in git-write yet"`（`plan` 返回空序列）。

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
`GitCliWriteEngine` 显式 API 调用；`Stage` / `Unstage` / `Stash` / `StashPop` / `Tag`
仍返回明确的 `"not implemented in git-write yet"`。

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
  剩余 `WriteOp`（Stage/Unstage/Stash/StashPop/Tag）返回明确「not implemented」。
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
- `crates/git-write/src/{branch.rs,git.rs}` 共 7 项单元测试：worktree porcelain 解析、
  `BranchStart` argv 格式化、trace2 钩子解析、commit object 消息提取等。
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
- GPG/SSH 签名、自定义 author/committer、`-m` 多段消息、交互式编辑器路径不在本
  crate 范围（签名/author 见 #69）。
- 提交面板 UI、分支菜单 / 分支树 UI（`crates/ui-workbench`）按任务范围拆分到后续独立
  issue，未改动。
- 交互式 rebase 拖拽排序 UI（`crates/ui-workbench`）与 merge/rebase 入口 UI 按任务范围
  拆分到后续 UI issue，未改动 `crates/ui-workbench` / `crates/github`。
