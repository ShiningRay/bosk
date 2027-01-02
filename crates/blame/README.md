# blame — Bosk blame 核心（issue #35 核心部分）

对应 `docs/plan.md` §7 Phase 3「blame 视图」与 GitHub issue #35 核心部分。
本 crate 只交付后台 blame 读 API；blame 视图 UI（虚拟列表、逐行 hover 摘要、
与 Diff/Commit 跳转）留待后续 UI issue。不改 `crates/ui-workbench`、
`crates/github` 或任何既有 crate（仅新增 `crates/blame/**` 与 `Cargo.lock`
条目）。

依赖：仅 workspace 内 `task-scheduler`（path），**零新增第三方依赖**。
所有 blame 走系统 `git` CLI 子进程，参数以独立 argv 元素传递，绝不拼 shell
字符串。

## 能力与 API

| 能力 | API |
|---|---|
| 查询选项 | `BlameOptions { rev: Option<String>, line_range: Option<(u32, u32)>, detect_moves: bool, detect_copies: bool }` + `.rev()/.line_range()/.detect_moves()/.detect_copies()`（`line_range` 为 1-based 闭区间 → `-L start,end`；`detect_moves` → `-M`，`detect_copies` → `-C`，默认均关） |
| 执行选项 | `BlameExecOptions { git_binary, poll_interval }`（默认 `git` + 10ms；`DEFAULT_POLL_INTERVAL`） |
| 精确 argv | `blame_argv(repo, path, &BlameOptions) -> Result<Vec<String>, BlameError>`（返回传给 `Command::new(git_binary)` 的完整参数，不含可执行文件本身） |
| 简单执行 | `blame_file(repo, path, &BlameOptions) -> Result<BlameResult, BlameError>`（默认执行选项，不可取消） |
| 可取消执行 | `blame_file_cancellable(repo, path, &BlameOptions, &CancelToken)`（默认执行选项） |
| 完整执行 | `blame_file_with(repo, path, &BlameOptions, &BlameExecOptions, &CancelToken)` |
| 逐行结果 | `BlameLine { final_line, oid, author, author_mail: Option<String>, author_time: i64, summary, orig_line, content }` |
| 提交元数据 | `BlameCommit { oid, author, author_mail, author_time, author_tz, committer, committer_mail, committer_time, committer_tz, summary, filename, boundary, previous: Option<PreviousCommit> }`；`PreviousCommit { oid, filename }` |
| 结果 | `BlameResult { lines: Vec<BlameLine>, commits: HashMap<String, BlameCommit> }` + `.len()/.is_empty()/.commit(oid)` |
| 错误 | `BlameError { kind: BlameErrorKind, context, message, stderr }` + `Display/Error` |
| 取消令牌 | 复用并再导出 `task_scheduler::CancelToken` |

`author_mail` 去掉 porcelain 的 `<...>` 包裹（`author-mail` 缺失或空时为
`None`）；`author_time` 为 Unix 秒（UTC 时间戳，porcelain `author-time`）；
`content` 去掉 `\t` 前缀与行尾 LF，**保留 CRLF 的 `\r`**（与
`diff-core` 的 `PatchLine::content` 口径一致），非法 UTF-8 以替换字符解码。
`commits` 以 OID 去重；同一 OID 在多行重复出现时只保留首次解析的元数据。

工作区未提交行沿用 git 行为：`oid` 为 40 个 `0`，`author = "Not Committed Yet"`，
`author_mail = Some("not.committed.yet")`，`summary = "Version of <path> from <path>"`。

### 实际 argv（`Command::new(git_binary)` 的完整参数）

```text
-C <repo>
blame
--line-porcelain
[-L <start>,<end>]          # BlameOptions.line_range（1-based 闭区间）
[-M]                        # BlameOptions.detect_moves（默认关）
[-C]                        # BlameOptions.detect_copies（默认关）
[<rev>]                     # BlameOptions.rev
-- <path>                   # '--' 分隔 revision 与路径；路径可以 '-' 开头
```

spawn 前校验：`rev` 不得为空、含 NUL 或以 `-` 开头（防止被 git 当作选项）；
`line_range` 两个端点必须 ≥ 1 且 `start <= end`；`repo` / `path` 必须是合法
UTF-8、非空、不含 NUL。路径以 `--` 后的单个 argv 传递，含空格、分号、`$()`、
引号或前导 `-` 都不会被 shell 解释。

## 解析、流式读取、取消与错误

- **porcelain 解析**：`--line-porcelain` 每行重复头与元数据；实测 git 2.55
  的头行为 `<oid> <orig_line> <final_line> [<num_lines>]`，其中第 4 个字段
  只在部分行出现，故 3 或 4 字段均接受。支持 40/64 位十六进制 OID
  （SHA-1/SHA-256 仓库）。未知元数据键被忽略以保持向前兼容；元数据/内容
  缺字段、孤儿内容行、截断条目均返回 `MalformedOutput`。
- **流式 + 有界内存**：stdout 由后台线程按 LF 切行，经容量 256 行的有界
  `sync_channel` 交给调用线程逐行解析；队列满时读取线程阻塞形成背压。
  单行上限 16 MiB（超限返回 `MalformedOutput`），stderr 由另一线程排空且
  最多保留 64 KiB。解析过程不保留 porcelain 原文；最终结果按 API 契约保留
  `Vec<BlameLine>` 与去重后的 `HashMap<String, BlameCommit>`。
- **取消**：调用线程按 `poll_interval`（默认 10ms）检查 `CancelToken` 与
  子进程状态。取消时通过 `task_scheduler::kill_tree` 终止整棵 git 进程树
  （Unix 子进程以 `process_group(0)` 成为组长后 `kill -9 -<pgid>`；Windows
  `taskkill /PID <pid> /T /F`，并以 `child.kill()/wait()` 回收）；先丢弃
  接收端解除有界队列阻塞，再 join 两个读取线程，返回
  `Err(BlameErrorKind::Cancelled)`。预先取消的令牌不会 spawn 子进程；取消
  不返回部分结果。
- **二进制**：`git blame` 本身不会拒绝二进制文件（实测 git 2.55 会把 NUL
  作为内容输出）。本 crate 在解析内容行时若发现 NUL 字节即终止子进程并返回
  `BlameErrorKind::BinaryFile`。
- **空文件**：git 正常退出且 stdout 为空 → `Ok(BlameResult { lines: [], commits: {} })`。
- **错误分类**（`BlameErrorKind`）：

| 类别 | 触发条件 |
|---|---|
| `InvalidPath` | 仓库/文件路径为空、含 NUL、不是合法 UTF-8（spawn 前） |
| `InvalidRevision` | `rev` 为空、含 NUL、以 `-` 开头（spawn 前）；或 git 报 `bad revision` / `unknown revision` / `not a valid object name` / `ambiguous argument` |
| `InvalidRange` | `line_range` 端点为 0 或起点大于终点（spawn 前）；或 git 报 `file ... has only N lines` / `invalid line range` |
| `NotARepository` | git 报 `not a git repository` / `cannot change to` / `not a working tree` |
| `PathNotFound` | git 报 `no such path` / `does not exist in` / `exists on disk, but not in` / `is outside repository` / `pathspec ... did not match` |
| `BinaryFile` | 被 blame 的输出行内容含 NUL 字节（见下方限制） |
| `GitNotFound` | spawn git 返回 `NotFound` |
| `SpawnFailed` | 其他 spawn 失败或读取线程启动失败 |
| `ProcessFailed` | git 非零退出（非上述分类；如对象损坏、空仓库无 HEAD 的 `no such ref: HEAD`） |
| `MalformedOutput` | porcelain 头/元数据/内容格式错误、截断或单行超过 16 MiB |
| `Cancelled` | `CancelToken` 已触发（进程树已终止并回收） |
| `Io` | 等待子进程等 IO 失败 |

## 性能实测（真实 git、release）

环境：Windows 11 x86_64，`rustc 1.101.0 (4fe83d837 2026-12-22)`，
`cargo 1.102.0`，`git 2.55.0.windows.3`。

### 12,000 行合成夹具（4 次提交修改 3+1+1 行）

夹具由 `examples/bench_blame.rs` 用真实 `git init/add/commit` 构造，不 mock。
命令（每条各 5 次，先预热 1 次，取中位数）：

```powershell
cargo run --release -p blame --example bench_blame -- --repeat 5
```

| 测量项 | 中位数 | 均值 | 最小 / 最大 | 备注 |
|---|---:|---:|---:|---|
| 原始 `git blame --line-porcelain`（stdout 丢弃，不解析） | 1202.971 ms | 1194.460 ms | 1121.866 / 1289.481 ms | `raw_git_null` |
| 原始 `git blame` 捕获全部 stdout（`Command::output()`） | 959.437 ms | 1010.269 ms | 948.614 / 1184.032 ms | 输出 4,225,938 字节 |
| [`blame_file`](src/blame.rs) 端到端 | 989.532 ms | 991.053 ms | 945.725 / 1024.554 ms | 12,000 行 / 4 个提交 |

耗时主要在 git blame 本体（同机同夹具原始调用约 0.96–1.20 s）；流式解析与
结果构建相对很小。结果内存：`content_bytes = 491,869`，按 String capacity +
`Vec`/`HashMap` 容量估算的堆占用 `estimated_heap_bytes = 3,815,201`（约
3.64 MiB）。

### 纯解析耗时（真实 git porcelain 输出）

命令（20 次取中位数；输入由真实 `git blame --line-porcelain` 生成，12,000 行、
4,069,794 字节）：

```powershell
cargo test --release -p blame --lib bench_parse_real_porcelain_12k -- --ignored --nocapture
```

结果：中位数 **19.973 ms**，最小 17.036 ms，最大 27.873 ms，
约 **600,811 行/秒**（`PorcelainParser` 逐行解析 + 构建 `BlameResult`，
不含子进程/管道等待）。

### 进程内存采样

用 PowerShell 启动 `bench_blame.exe --repeat 5 --only-blame`，每 20 ms 刷新
采样 `Process.WorkingSet64` 取峰值：

| 指标 | 数值 |
|---|---:|
| 峰值 WorkingSet64（含 Rust 运行时与分配器；不含原始 stdout 捕获） | 21,528,576 字节（20.53 MiB） |
| 单次结果 `estimated_heap_bytes`（12,000 行） | 3,815,201 字节（3.64 MiB） |
| 流式中间缓冲上界 | 256 行队列 + 64 KiB stderr + 16 MiB 单行上限 |

### repo-1m 夹具（尝试，未完成）

尝试在 `C:\Users\ShiningRay\bench-fixtures\repo-1m`（1,000,000 提交）上测
`src/module_00/file_000.txt`（13 行），release 单次运行 30 s 未返回，已终止
进程并确认无残留 git 进程。该夹具上的 blame 耗时**未验证**；耗时
`git blame` 在大历史下受路径历史遍历主导，后续可考虑 commit-graph/限制
历史范围等优化。

## 测试清单（`cargo test -p blame`）

全部使用真实 git 临时仓库/真实子进程，不 mock。

单元测试（`src/lib.rs` 内 6 项常规 + 1 项 `#[ignore]` 性能基准）：

- `parser::tests::parses_three_and_four_field_headers_and_metadata`：3/4 字段头、
  metadata、boundary/previous/filename、tab 内容、CRLF 的 `\r`、空内容行、
  未知键忽略。
- `parser::tests::rejects_nul_content_as_binary`：内容 NUL → `BinaryFile`。
- `parser::tests::rejects_malformed_and_truncated_entries`：孤儿内容行、坏头、
  截断、坏时间戳 → `MalformedOutput`。
- `parser::tests::accepts_sha256_oids_and_strips_optional_angle_brackets`：
  64 位 OID、无尖括号邮箱。
- `error::tests::classifies_repository_path_range_and_revision_errors`：跨平台
  git 错误文案分类。
- `blame::tests::default_poll_interval_is_ten_millis`：默认轮询间隔。
- `#[ignore] parser::tests::bench_parse_real_porcelain_12k`：真实 git 输出解析基准。

集成测试 `tests/blame_e2e.rs`（13 项）：

- `multi_author_multi_commit_blame_attributes_each_line`：多作者/多次提交逐行
  oid/author/mail/time/summary/orig_line/final_line/content 与提交元数据。
- `line_range_returns_absolute_final_lines_and_clamps_end`：`-L` 2..4、单行、
  结束行超出 EOF 被 git 截断、起始行超过 EOF → `InvalidRange`。
- `invalid_ranges_are_rejected_before_spawn`：0 端点 / 起点>终点在 spawn 前
  拒绝（用缺失 git 二进制证明未 spawn）。
- `revision_limits_blame_to_historical_snapshot`：`HEAD~1` / 根 OID 历史快照；
  坏 revision → `InvalidRevision`。
- `invalid_revisions_and_paths_are_rejected_before_spawn`：空/前导 `-`/NUL rev、
  空/NUL path、空 repo。
- `renamed_file_is_followed_and_move_copy_flags_are_optional`：整文件 rename
  默认跟随、`-M`/`-C` 选项运行并保留归属。
- `empty_file_returns_no_lines_and_no_commits`：空文件成功且无行/无提交。
- `missing_file_non_repository_and_binary_errors_are_classified`：
  `PathNotFound` / `NotARepository` / `BinaryFile`。
- `missing_git_binary_is_classified_as_git_not_found`：`GitNotFound`。
- `corrupt_object_is_classified_as_process_failed_with_stderr`：破坏父提交 blob
  → `ProcessFailed` 且保留 stderr。
- `uncommitted_working_tree_line_uses_zero_oid_and_not_committed_yet`：工作区
  未提交行全零 OID 与 `Not Committed Yet` 元数据。
- `crlf_tabs_empty_lines_utf8_and_missing_final_newline_are_preserved`：CRLF 的
  `\r`、tab、空行、中文/emoji、无尾换行。
- `argv_is_exact_and_special_paths_and_shell_metacharacters_are_safe`：默认/
  全选项 argv 精确断言（`--`、无 `-f`/`--force`、无 shell 拼接），并用含
  空格/分号/`$()` 路径与前导 `-` 文件名真实执行。

集成测试 `tests/cancel.rs`（2 项）：

- `pre_cancelled_token_returns_cancelled_without_spawning`：预取消 + 缺失 git
  二进制 → `Cancelled`（证明未 spawn）。
- `cancel_mid_blame_returns_quickly_and_kills_git_tree`：25,000 行 × 200 次
  修改真实 fast-import 夹具，50ms 时 worker 仍在运行后取消 → `Cancelled`，
  取消延迟上限 2s，取消后按唯一 marker 查询无残留 git 进程。

集成测试 `tests/large_file.rs`（1 项）：

- `twelve_thousand_line_file_attributes_all_lines`：12,000 行、3 作者/3 提交，
  验证全部 12,000 行归属、内容与 `-L 99,101` 范围。

Doc-tests：2 项 `no_run` 示例编译通过。

## 本地验证

- `cargo test -p blame`：6 单元（1 项 ignored 性能基准不在该命令运行）/13
  e2e/2 cancel/1 large/2 doctests 全绿。
- `cargo clippy -p blame --all-targets -- -D warnings`：全绿。
- `cargo +1.99.1 fmt -p blame -- --check`：全绿（本机 stable 缺 rustfmt）。
- `cargo build --release -p blame`：成功。
- 三平台 CI（ubuntu/macos/windows）由 PR 门禁覆盖；本机只直接验证 Windows。

## 限制与未验证项

- **范围**：不含 UI（虚拟列表、逐行 hover 摘要、Diff/Commit 跳转留后续 issue）；
  不改 `crates/ui-workbench` / `crates/github` / 根 `Cargo.toml` / `docs/` /
  `LICENSE`。
- **二进制检测**：仅检查被 blame 输出行是否含 NUL。由于 git blame 只输出所选
  行，使用 `-L` 且所选范围不含 NUL 时二进制文件可能按文本返回；无 NUL 的
  二进制内容按 git 文本口径处理。跨平台二进制文案未依赖。
- **`-M`/`-C`**：只按布尔选项各传一次；未提供阈值参数（如 `-C20` / 重复 `-C`），
  未深入验证复杂跨文件 copy 的归属变化；整文件 rename 由 git blame 默认跟随，
  测试同时覆盖 `-M`/`-C` 开关。
- **路径**：要求 UTF-8 的仓库相对路径（沿用 git 路径写法）；非 UTF-8 路径在
  spawn 前以 `InvalidPath` 拒绝。绝对路径/仓库外路径由 git 报错并归为
  `PathNotFound`。
- **行范围**：仅数字 1-based 闭区间；不支持 `-L :funcname`。结束行超出 EOF 由
  git 截断；起始行超出 EOF 归类为 `InvalidRange`。
- **空仓库**：无 HEAD 时 git 报 `no such ref: HEAD`，归类为 `ProcessFailed`
  （尚未单独建模）。
- **`commits` 去重**：按 OID 去重；若 `-C` 使同一 OID 贡献不同 `filename` 的行，
  行结构不携带 `filename`，map 中只保留首次解析的文件名。
- **取消**：不返回部分结果；本地仅验证 Windows 中途取消与进程树清理，Linux/
  macOS 的进程组 kill 由 CI 测试覆盖。
- **repo-1m**：blame 单文件 30s 内未完成，未取得性能/内存数字（见上）。
- **超大单行**：超过 16 MiB 的单行返回 `MalformedOutput`，未针对这类输入做
  专门基准。
