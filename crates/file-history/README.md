# file-history — Bosk 文件历史核心（issue #36 核心部分）

对应 `docs/plan.md` §7 Phase 3「文件历史」与 GitHub issue #36 核心部分。
本 crate 只交付后台单文件历史读 API 与 diff 参数计划；文件历史视图 UI
（虚拟列表、与 Diff 视图联动）留待后续 UI issue（#117）。不修改
`crates/ui-workbench`、`crates/github`、`crates/blame` 或任何既有 crate
（仅新增 `crates/file-history/**` 与 `Cargo.lock` 条目）。

依赖：仅 workspace 内 `task-scheduler`（path），**零新增第三方依赖**。
所有历史查询走系统 `git` CLI 子进程，参数以独立 argv 元素传递，绝不拼
shell 字符串。

## 能力与 API

| 能力 | API |
|---|---|
| 查询选项 | `FileHistoryOptions { rev: Option<String>, follow: bool（默认 true）, limit: Option<usize> }` + `.rev()/.follow()/.limit()`（`.follow(bool)` 可关闭；`.limit(n)` 必须 ≥ 1） |
| 执行选项 | `FileHistoryExecOptions { git_binary, poll_interval }`（默认 `git` + 10ms；`DEFAULT_POLL_INTERVAL`） |
| 精确 argv | `file_history_argv(repo, path, &FileHistoryOptions) -> Result<Vec<String>, FileHistoryError>`（返回传给 `Command::new(git_binary)` 的完整参数，不含可执行文件本身） |
| 简单执行 | `file_history(repo, path, &FileHistoryOptions) -> Result<FileHistoryResult, FileHistoryError>`（默认执行选项，不可取消） |
| 可取消执行 | `file_history_cancellable(repo, path, &FileHistoryOptions, &CancelToken)` |
| 完整执行 | `file_history_with(repo, path, &FileHistoryOptions, &FileHistoryExecOptions, &CancelToken)` |
| 结果 | `FileHistoryResult { commits: Vec<FileCommit>, truncated: bool }` + `.len()/.is_empty()` |
| 提交记录 | `FileCommit { oid, author, author_time, committer_time: Option<i64>, subject, status: FileChangeStatus, old_path: Option<String>, new_path: Option<String> }` |
| 变更状态 | `FileChangeStatus { Added, Modified, Deleted, Renamed, Copied, TypeChanged, Unmerged, Unknown }` + `.from_code(char)/.code()/.has_source_path()` |
| Diff 参数计划 | `file_diff_argv(repo, commit, path) -> Result<Vec<String>, FileHistoryError>`（`git diff-tree` 参数，供 UI 调用 diff 渲染层查看某 commit 对 path 的补丁） |
| 错误 | `FileHistoryError { kind: FileHistoryErrorKind, context, message, stderr }` + `Display/Error` |
| 取消令牌 | 复用并再导出 `task_scheduler::CancelToken` |
| 记录格式常量 | `LOG_FORMAT = "%x1e%H%x1f%an%x1f%at%x1f%ct%x1f%s"` |

### 字段语义

- `oid`：`%H`，完整 40 位 SHA-1 或 64 位 SHA-256 十六进制。
- `author`：`%an` 作者名；`author_time`：`%at` Unix 秒（UTC）；`committer_time`：
  `%ct` Unix 秒（UTC，`Option` 但正常总为 `Some`）；`subject`：`%s` 提交标题。
- `status`：git `--name-status` 的状态字母映射（`A/M/D/R/C/T/U/X`）。
- `old_path` / `new_path`：
  - `Added` / `Modified` / `TypeChanged` / `Unmerged` / `Unknown`：`old_path = None`，
    `new_path = Some(path)`；
  - `Deleted`：`old_path = Some(被删路径)`，`new_path = None`；
  - `Renamed` / `Copied`：`old_path = Some(来源路径)`，`new_path = Some(目标路径)`。
- `commits` 顺序与 `git log` 输出一致（默认新→旧）；`limit` 截断时保留最新
  `limit` 条并置 `truncated = true`。

### 实际 argv（`Command::new(git_binary)` 的完整参数）

```text
-C <repo>
-c core.quotepath=false
log
[--follow]                      # follow=true（默认）；follow=false 时不带
--diff-merges=first-parent      # 合并提交输出相对第一父提交的一份状态
--name-status
-M                              # 重命名检测（默认阈值）
--format=%x1e%H%x1f%an%x1f%at%x1f%ct%x1f%s
[--max-count=<limit + 1>]       # 仅 limit=Some(n)；多取一条判定 truncated
[<rev>]                         # FileHistoryOptions.rev
-- <path>                       # '--' 分隔 revision 与路径；路径可以 '-' 开头
```

spawn 前校验：`repo` / `path` 必须为合法 UTF-8、非空、不含 NUL；`rev` 不得
为空、含 NUL 或以 `-` 开头（防选项注入）；`limit` 不得为 0 且 `limit + 1`
不得溢出，否则 `InvalidOptions`。路径作为 `--` 后的单个 argv 传递，含空格、
分号、`$()`、引号、中文或以 `-` 开头都不会被 shell 解释。

`-c core.quotepath=false` 让非 ASCII（中文）路径原样以 UTF-8 输出；引号/控制
字符路径仍按 git 的 C 风格引号（`\t`、`\n`、`\ooo` 等）由解析器解码。

## 跨重命名追踪（`--follow`）

- `follow = true`（默认）：`git log --follow --name-status -M`。
  - 纯改名：提交状态 `Renamed`，`old_path`/`new_path` 分别为改名前后路径；
    改名前的更早历史继续返回。
  - 改名 + 修改：同一提交仍返回 `Renamed`（带相似度检测），`old_path`/`new_path`
    正确，之前历史不丢。
  - 删除文件：删除提交 `Deleted`（`old_path` 为被删路径，`new_path = None`）；
    `--follow` 仍能沿历史回溯（包括删除前的改名/复制来源）。
  - 复制：git `--follow` 检测到复制时输出 `Copied`（`old_path` 为来源、
    `new_path` 为目标），并继续沿来源路径回溯更早历史。
  - 以旧路径（当前已不存在的名字）查询时，`--follow` 会返回"改名离开"的
    删除提交以及更早的改名/新增历史。
- `follow = false`：不带 `--follow`，历史在改名处截止（git 会把改名后的文件
  视为新增），也不会跨复制追踪来源历史。

`--follow` 只对单路径有效；本 crate 的 API 就是单文件历史，因此始终只传一个
路径。非常小或相似度低于 `-M` 默认阈值的改名会被 git 视为删除 + 新增。

## 解析、流式读取、取消与错误

- **记录格式**：每条提交以 ASCII RS（`0x1e`）开头，字段以 US（`0x1f`）分隔
  （`splitn(5)` 保留 `subject` 中可能出现的分隔符）；`--name-status` 行
  `<status>[\t<path>]` 或 `R<score>\t<old>\t<new>` / `C<score>\t<old>\t<new>`
  归属于最近的提交头。空行忽略。一个提交有多条状态行时取第一条；没有状态行
  时产出 `Unknown`（正常 argv 下 `--diff-merges=first-parent` 让每个提交都有
  状态）。畸形记录（缺字段、非法 OID/时间戳、状态行无提交头、路径为空或
  引号转义非法）返回 `MalformedOutput`。
- **流式 + 有界内存**：stdout 由后台线程按 LF 切行，经容量 256 行的有界
  `sync_channel` 交给调用线程逐行解析；单行上限 16 MiB（超限返回
  `MalformedOutput`）；stderr 由另一线程排空并最多保留 64 KiB。`limit = Some(n)`
  时 git 侧 `--max-count=n+1` 限流、解析器最多保存 `n+1` 条，最终截断为 `n`
  条；`limit = None` 时返回 git 输出范围内的全部历史。
- **取消**：调用线程按 `poll_interval`（默认 10ms）轮询 `CancelToken` 与子进程
  状态；取消时通过 `task_scheduler::kill_tree` 终止整棵 git 进程树（Unix 子
  进程 `process_group(0)` 成组后 `kill -9 -<pgid>`；Windows
  `taskkill /PID <pid> /T /F`，再以 `child.kill()/wait()` 回收），返回
  `Err(FileHistoryErrorKind::Cancelled)`。预先取消的令牌不会 spawn 子进程；
  取消不返回部分结果。
- **错误分类**（`FileHistoryErrorKind`）：
  - `InvalidPath`：repo/path 非法 UTF-8、空或含 NUL；
  - `InvalidOptions`：`limit = 0` 或 `limit + 1` 溢出；
  - `InvalidRevision`：rev/commit 为空、含 NUL、以 `-` 开头，或 git 报
    `bad revision` / `unknown revision` / `ambiguous argument`；
  - `NotARepository`：非仓库目录、不存在的目录（`not a git repository` /
    `cannot change to`）；
  - `EmptyRepository`：仓库尚无提交（`does not have any commits yet`）；
  - `PathNotFound`：git 正常退出但没有该路径的任何提交（不存在、未提交、或在
    指定 revision 下不存在）；
  - `GitNotFound`：配置的 git 可执行文件不存在；
  - `SpawnFailed`：子进程或读取线程启动失败；
  - `ProcessFailed`：git 非零退出（含损坏对象 `bad object` / `unable to read`）；
  - `MalformedOutput`：输出不符合约定格式；
  - `Cancelled`：被取消；
  - `Io`：管道/等待等 IO 错误。
- **Diff 参数计划**：`file_diff_argv` 返回

```text
-C <repo> -c core.quotepath=false diff-tree --no-commit-id --patch --root
--diff-merges=first-parent -M <commit> -- <path>
```

  根提交可输出新增补丁；合并提交输出相对第一父提交的单份补丁；`<commit>`
  不得为空/含 NUL/以 `-` 开头，`<path>` 为空/含 NUL 拒绝。本 crate 只规划
  参数，不执行也不解析 diff（diff 渲染由既有 diff 引擎/后续 UI 负责）。

## 测试

全部测试使用真实 `git` 临时仓库（不 mock git 输出）：

- `tests/file_history_e2e.rs`（11 项）：
  1. 线性多提交历史：顺序（新→旧）、oid/author/author_time/committer_time/
     subject/status、`rev` 过滤（HEAD~ 与根提交）；
  2. 跨重命名 follow：纯改名 + 改名并修改的完整历史、`old_path`/`new_path`、
     `follow=false` 截止、旧路径查询；
  3. 复制与删除：已删除文件的 `Copied` → 来源 `Added` 历史链、`follow=false`
     对比、来源文件历史不受影响；
  4. `limit` 截断：limit=1/5/12/13 与 `truncated` 精确语义；
  5. 大历史：fast-import 3,000 提交，limit=10 返回 10 条且 truncated，无 limit
     返回全部 3,000 条；
  6. 空仓库 `EmptyRepository`、缺失路径/未提交/旧 rev 下不存在 `PathNotFound`、
     非仓库/缺失仓库目录 `NotARepository`、坏 revision `InvalidRevision`；
  7. 损坏提交对象 `ProcessFailed`（带 stderr）；
  8. argv 精确断言（默认与 rev+follow=false+limit）、参数校验先于 spawn、
     缺失 git `GitNotFound`、空格/分号/`$()`/`-` 开头/中文路径真实执行；
  9. `file_diff_argv` 精确断言与真实补丁执行（根提交新增、普通提交修改）；
  10. 合并提交只出现一次（`--diff-merges=first-parent`）与合并 diff 补丁；
  11. 选项默认值与构造器。
- `tests/cancel.rs`（2 项）：预取消不 spawn；fast-import 50,000 提交真实历史
  中途取消返回 `Cancelled`、取消延迟有界、残留 git 进程为 0。
- `src/parser.rs` / `src/error.rs` / `src/history.rs` 单元测试（6 项）：状态码
  解析、引号路径与 SHA-256 OID、畸形记录、stderr 分类、默认轮询间隔。
- doc-tests（3 项）：示例代码编译。

## 验证命令

```sh
cargo +1.99.1 fmt -p file-history -- --check
cargo clippy -p file-history --all-targets -- -D warnings
cargo test -p file-history
cargo build --release -p file-history
```

## 边界与未覆盖

- 本 crate 只提供后台单文件历史读 API 与 diff 参数计划；文件历史视图 UI、
  与 Diff 视图联动留待后续 UI issue（#117）。
- 非 UTF-8 路径以 `InvalidPath` 拒绝（与既有 blame crate 一致）。
- 合并提交按 `--diff-merges=first-parent` 口径展示相对第一父提交的变更；
  不做多父逐父展开。
- 图形化/跨平台真机仅由 CI 三平台覆盖；Windows 本机与 CI 测试为真实 git。

## 修改记录

- 2027-01：Bosk #36 核心落地（`crates/file-history`，不触碰 UI 与既有 crate）。
