# git-write — Bosk 提交 / Amend 与分支写路径执行器（#24 / #25 核心部分）

对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」、GitHub issue #24
与 issue #25 的核心 crate。只做写路径执行器：提交面板与分支菜单 UI 拆为后续
独立 issue；本 crate 不改 `crates/git-engine`、`crates/ui-workbench`、
`crates/github`、根 `Cargo.toml`、`docs/`、`LICENSE`。

依赖：仅 workspace 内 `git-engine`（path），**零新增第三方依赖**。全部写操作走系统
`git` CLI 子进程、argv 数组传参，绝不拼 shell 字符串。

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

- 未验证 Linux / macOS 运行期（仅使用可移植 std API；Unix 上钩子可执行位、临时文件
  0600、trace2 行为未上真机；branch/worktree 路径比较在 Unix 上为精确路径比较）。
  本机 Windows 已实测，包括 linked worktree 路径冲突。
- 未验证 Git for Windows 2.55 之外的 GNU git 版本；`git switch` 需要 Git ≥ 2.23。
  `NotMerged` 依靠 git stderr 的 `not fully merged` 英文提示；非英文 locale 下会退化
  为 `Precondition` 通用错误但仍保留原始 stderr，不会误删分支。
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
