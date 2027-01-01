# git-write — Bosk 提交 / Amend 写路径执行器（issue #24 核心部分）

对应 `docs/plan.md` §7 Phase 2、§10.7「钩子与模板实测项」与 GitHub issue #24 核心 crate。
只做 `Commit` / `Amend` 路径：提交面板 UI 拆为后续独立 issue；本 crate 不改
`crates/git-engine`、`crates/ui-workbench`、根 `Cargo.toml`、`docs/`、`LICENSE`。

依赖：仅 workspace 内 `git-engine`（path），**零新增第三方依赖**。全部写操作走系统
`git` CLI 子进程、argv 数组传参，绝不拼 shell 字符串。

## 能力与 API

| 能力 | API |
|---|---|
| 构造引擎（绑定仓库；可指定临时目录） | `GitCliWriteEngine::new(repo)` / `.with_temp_dir(dir)` |
| 普通提交 / amend / `--allow-empty` | `GitCliWriteEngine::commit(CommitRequest)` → `CommitOutcome { oid, final_message }` |
| 精确 argv（供日志 / dry-run / 测试） | `GitCliWriteEngine::commit_argv(message_file, amend, allow_empty)` |
| 实现 `GitWriteEngine` | `run(WriteOp::Commit { message_file, allow_empty }, on_event)`；`plan(&op)` 返回精确 argv 序列 |
| 失败保留原稿 | `CommitError::Rejected { hook_output, draft }` / `CommitError::Failed { error, draft }` |
| 映射到 `WriteErrorKind` | `impl From<CommitError> for WriteError`、`CommitError::kind() / draft() / hook_output() / to_write_error()` |

`CommitRequest` 字段：`message`（原稿）、`amend`、`allow_empty`；自定义 author 与
GPG/SSH 签名留给后续 #69。其它 `WriteOp`（`Stage` / `Unstage` / 分支 / stash / tag）
在本 crate 明确返回 `WriteErrorKind::Other` + `"not implemented in git-write yet"`
错误（`plan` 返回空序列），由后续 issue 补齐。

## 硬性不变量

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
   成功且标记文件不存在。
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

`crates/git-write/tests/commit_e2e.rs` 使用真实临时 git 仓库（无 mock），覆盖：

- 普通提交（内容 / 作者 / 多行 UTF-8 消息 / `cat-file` 读回）、`WriteOp::Commit` 的
  `plan` 与 `Command`/`CommandDone` 事件一致且不删除调用方消息文件；
- amend 仅改消息 / 追加暂存改动（作者保留、单提交、tree 更新）；amend 下
  `prepare-commit-msg` 改写与 `commit-msg` 改写 / 拒绝（原提交与草稿均保留）；
- 无改动失败保留草稿 + `--allow-empty` 成功；`index.lock` → `LockConflict`；
- `prepare-commit-msg` 改写（普通与 amend）、`commit-msg` 拒绝（含 stdout/stderr
  捕获、HEAD/index 不变、草稿保留）、静默拒绝 trace2 识别、`pre-commit` 拒绝与
  默认运行；
- `commit.template` 在 `-F` / `-m` 下被忽略，仅编辑器路径生效；
- 不调用编辑器、`GIT_TERMINAL_PROMPT=0` / `GIT_EDITOR` / `GIT_SEQUENCE_EDITOR`
  环境注入、临时文件清理；
- 所有 flag 组合的 argv 永不含 `--no-verify` / `-m` / `--message`；
- 其它 `WriteOp` 返回明确「not implemented」错误。

验证命令（本机 Windows，结果见 PR 描述）：

```sh
cargo test -p git-write
cargo clippy -p git-write --all-targets -- -D warnings
cargo build --release -p git-write
cargo test -p git-engine
```

本机环境备注：系统级 Git 配置为 `core.autocrlf=true`，而既有
`crates/git-engine/tests/remote_e2e.rs` 的 3 项 pull 断言直接读取工作区并期望 LF；
裸环境跑 `cargo test -p git-engine` 会因该既有夹具得到 CRLF 而失败，设
`GIT_CONFIG_NOSYSTEM=1` 后 `git-engine` 全部 84 项（30+11+10+22+6+4+1 doctest）
通过。本 crate 未改动 `crates/git-engine`；`cargo test -p git-write` 在裸环境全绿
（因为自有夹具显式设置 `core.autocrlf=false`）。

## 未验证 / 后续

- 未验证 Linux / macOS 运行期（仅使用可移植 std API；Unix 上钩子可执行位、临时文件
  0600、trace2 行为未上真机）。Windows 已实测。
- 未验证 Git for Windows 2.55 之外的 GNU git 版本；trace2 缺失时仅能靠 stderr 文本
  兜底，静默钩子拒绝可能退化为 `Other`。
- 本机工具链未安装 `rustfmt`（`cargo-fmt.exe` 缺失），未运行 fmt check。
- GPG/SSH 签名、自定义 author/committer、`-m` 多段消息、交互式编辑器路径不在本
  crate 范围（签名/author 见 #69）。
- 提交面板 UI（`crates/ui-workbench`）按任务范围拆分到后续独立 issue，未改动。
