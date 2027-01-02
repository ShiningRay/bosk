# history-search — Bosk 历史搜索核心（issue #44 核心部分）

对应 `docs/plan.md` §7 Phase 4「历史搜索（作者/路径/文本/-S pickaxe）」与
GitHub issue #44 核心部分。本 crate 只交付后台搜索 API；搜索面板与结果虚拟
列表 UI 留待后续 UI issue。不改 `crates/ui-workbench`、`crates/github` 或任何
既有 crate（仅新增 `crates/history-search/**` 与 `Cargo.lock` 条目）。

依赖：仅 workspace 内 `task-scheduler`（path），**零新增第三方依赖**。
所有搜索走系统 `git` CLI 子进程，参数以 argv 数组传递，绝不拼 shell 字符串。

## 能力与 API

| 能力 | API |
|---|---|
| 查询模型 | `SearchQuery { author, paths, message, pickaxe, regex, all_refs, limit }` + 链式构造 `.author()/.path()/.paths()/.message()/.pickaxe()/.pickaxe_s()/.pickaxe_g()/.regex()/.all_refs()/.limit()` |
| 内容 pickaxe | `Pickaxe::S(String)` → `-S<string>`（出现次数增删，字面量）；`Pickaxe::G(String)` → `-G<regex>`（diff 新增/删除行正则） |
| 精确 argv | `search_argv(&SearchQuery) -> Result<Vec<String>, SearchError>`（与执行完全一致，供日志/断言） |
| 流式回调执行 | `search_repo(repo, &query, &CancelToken, on_hit) -> Result<SearchOutcome, SearchError>` |
| 带选项执行 | `search_repo_with(repo, &query, &SearchOptions, &CancelToken, on_hit)`（`SearchOptions { git_binary, poll_interval }`） |
| 收集式执行 | `search_repo_collect` / `search_repo_collect_with` → `CollectedSearch { hits, outcome }` |
| 命中 | `SearchHit { oid, author, email, date, subject }`（`%H/%an/%ae/%aI/%s`） |
| 摘要 | `SearchSummary { total_returned, truncated, duration }` |
| 结局 | `SearchOutcome::Completed(SearchSummary)` / `SearchOutcome::Cancelled(SearchSummary)`；`.summary()` / `.is_cancelled()` / `.into_summary()` |
| 错误 | `SearchError { kind: SearchErrorKind, context, message, stderr }` + `Display/Error` |
| 取消令牌 | 复用并再导出 `task_scheduler::CancelToken` |

`SearchQuery` 默认值：`regex = false`（作者/消息按字面量匹配）、`all_refs = false`、
`limit = DEFAULT_LIMIT = 500`。至少需要一个过滤条件（`author` / `message` /
`pickaxe` / `paths`）；空查询、`limit = 0`、空模式、含 NUL 的值在 spawn 前以
`InvalidQuery` 拒绝。

### `regex` 语义

- `regex = false`：`--grep` / `--author` 追加 `--fixed-strings`（字面量；`[` 等
  特殊字符不再触发正则错误）。
- `regex = true`：`--grep` / `--author` 追加 `--extended-regexp`（POSIX ERE）。
- `-S<string>` 恒为字面量；`-G<regex>` 恒为 git 正则（实测 `--fixed-strings`
  不影响 `-G`，故仅存在作者/消息条件时才追加 `--fixed-strings` /
  `--extended-regexp`）。
- `message` 匹配完整提交消息（主题+正文）；`SearchHit.subject` 只返回标题。
- 非法正则（`--grep`/`--author` 正则模式或 `-G`）由 git 报错并归类为
  `InvalidRegex`（stderr 原文保留在 `SearchError.stderr`）。

### 实际 argv（`git -C <repo>` 之后，顺序固定）

```text
log
--format=%H%x1f%an%x1f%ae%x1f%aI%x1f%s
-z
--date-order
--max-count=<limit + 1>
[--all]
[--author=<author>]
[--grep=<message>]
[--extended-regexp | --fixed-strings]        # 仅当 author 或 message 存在
[-S<pattern> | -G<pattern>]
[-- <path>...]
```

记录以 `-z` 的 NUL 分隔，字段以 ASCII unit separator（0x1f）分隔；每条记录
独立解析，不依赖行切分，标题/作者中的空格、引号或换行不会破坏解析。

## 执行、截断、取消与错误语义

- **流式读取，不载入全量**：stdout 由后台读取线程按 NUL 切分记录，经 `mpsc`
  交给调用线程逐条回调 `on_hit`；stderr 由另一读取线程排空并最多保留 64 KiB
  用于错误分类。git 侧用 `--max-count=<limit + 1>` 限制输出条数，进程内最多
  缓冲 `limit + 1` 条记录。
- **截断判定**：比 `limit` 多取一条；实际命中超过 `limit` 时只回调前 `limit`
  条并把 `summary.truncated` 置真；恰好 `limit` 条时 `truncated = false`。
- **后台执行**：`search_repo` 阻塞调用线程但子进程/管道读取在后台线程；可在
  `task_scheduler::Scheduler` 工作线程中调用（见 `src/lib.rs` 文档示例与
  `scheduler_background_search_delivers_hits` 测试）。
- **取消**：调用线程按 `poll_interval`（默认 10ms）检查 `CancelToken` 与子进程
  状态。取消时通过 `task_scheduler::kill_tree` 终止整棵 git 进程树（Unix 子进程
  以 `process_group(0)` 成为组长后 `kill -9 -<pgid>`；Windows
  `taskkill /PID <pid> /T /F`，并以 `child.kill()/wait()` 回收），join 读取线程
  后返回 `Ok(SearchOutcome::Cancelled(..))`，不进入错误通道；取消前已回调的
  命中数保留在 summary。
- **空结果 / 空仓库 / 无仓库**：
  - 无命中 → `Completed { total_returned: 0, truncated: false }`；
  - 尚无提交的 git 仓库（git 报 `your current branch ... does not have any
    commits yet`）→ 有效仓库上的空结果，`Completed { total_returned: 0 }`；
  - 非 git 目录 / 路径不存在 → `NotARepository`。
- **错误分类**（`SearchErrorKind`）：

| 类别 | 触发条件 |
|---|---|
| `InvalidQuery` | 空查询 / `limit = 0` 或 `usize::MAX` / 空模式 / 含 NUL（spawn 前） |
| `NotARepository` | git stderr 为 `not a git repository` / `cannot change to` / `not a working tree` |
| `InvalidRegex` | git stderr 为正则错误（`--grep`、`--author`、`-G`）；跨平台文案：Linux/glibc `Invalid regular expression` / `fatal: command line, '[': ...`，macOS/BSD `brackets ([ ]) not balanced` / `parentheses ( ) not balanced` 等 |
| `GitNotFound` | spawn git 返回 `NotFound` |
| `SpawnFailed` | 其他 spawn 失败或读取线程启动失败 |
| `ProcessFailed` | git 非零退出（非上述分类；如对象损坏） |
| `MalformedOutput` | git 输出记录字段数不足或 OID 为空 |
| `Io` | 等待子进程等 IO 失败 |

## repo-1m 实测（真实夹具，release）

- 夹具：`C:\Users\ShiningRay\bench-fixtures\repo-1m`，`git rev-list --count HEAD`
  = 1,000,000（`HEAD = main`，另有 8 个特性分支引用）。
- 环境：Windows 11 / `rustc 1.101.0 (4fe83d837 2026-12-22)` / `cargo 1.102.0` /
  `git 2.55.0.windows.3`。
- 运行命令：

```powershell
$env:BOSK_REPO_1M = 'C:\Users\ShiningRay\bench-fixtures\repo-1m'
cargo test --release -p history-search --test repo_1m -- --ignored --nocapture --test-threads=1
```

| 用例 | limit | 命中 | truncated | 耗时（`SearchSummary.duration`） |
|---|---:|---:|---|---:|
| `--author="Bosk Bench"` | 500 | 500 | true | 6.031 s |
| `--grep="update"`（字面量 `--fixed-strings`） | 500 | 500 | true | 5.998 s |
| `--grep="update"` + `-- src/module_00` | 500 | 500 | true | 7.447 s |
| `-S"中文内容文件用于检验编码转换"` pickaxe | 50 | 50 | true | 6.012 s |

取消实测（`repo_1m_cancel_after_100ms_kills_git_tree` /
`repo_1m_scheduler_background_search_can_cancel`）：用夹具中不存在的 pickaxe
marker 触发全历史 diff 扫描，确认 git 进程已启动后等待 100ms 再触发取消：

| 路径 | 返回结局 | 取消延迟（触发 cancel → 返回） | 残留 git 进程 |
|---|---|---:|---:|
| 直接 `CancelToken` | `Cancelled`，0 命中 | 214.0 ms | 0 |
| `task_scheduler::Scheduler` 后台任务（`handle.cancel_token().cancel()`） | `Cancelled`，0 命中 | 218.0 ms | 0 |

取消延迟主要来自 Windows `taskkill /T /F` 进程启动开销；两者均远小于测试
上限 2s，且取消后按唯一 marker 查询系统进程无残留。

**耗时说明**：任务要求的 argv 固定包含 `--date-order`。该夹具没有
`commit-graph`，git 在 `--date-order` 下会先遍历全部 100 万提交，形成约 6s
的基线（同机原始 `git log --author=... --max-count=501` 去掉 `--date-order`
实测约 0.11s）。因此上表 6–7.6s 主要是 git 的日期排序遍历成本，而非结果流
式解析/限流成本；取消延迟与内存有界（最多 `limit + 1` 条）不受此影响。
后续如需降低大仓首屏耗时，可考虑为仓库生成 commit-graph 或提供显式排序选项
（本任务未改既有接口/夹具）。

## 测试清单（`cargo test -p history-search`）

`tests/history_search_e2e.rs`（真实 git 临时仓库，13 项全绿）：

- `author_and_message_conditions_match_expected_commits`：作者/消息字面量与
  正则（`^` 锚点）、命中字段（oid/author/email/ISO 日期/subject）断言。
- `path_filters_match_files_and_combinations`：单路径、多路径、含空格路径、
  不存在路径空结果。
- `pickaxe_s_and_g_match_content_changes`：`-S` 增删（出现次数变化，含
  count 不变的反例）、`-G` 正则/交替正则与 `--all` 分支可见性。
- `combined_filters_intersect_and_empty_results_are_ok`：作者×路径×消息×
  pickaxe 组合、空结果、流式回调计数。
- `all_refs_controls_branch_visibility`：默认只搜 HEAD 可达历史，`--all`
  包含未合入特性分支。
- `limit_truncates_and_reports_more_results`：limit 截断、恰好等于 limit 不
  误报、超过结果数、回调次数 ≤ limit。
- `invalid_regex_is_classified_and_literal_brackets_are_safe`：`--grep`/
  `--author`/`-G` 非法正则 → `InvalidRegex`（含 stderr）；字面量 `[`/`[draft]`
  不报错且命中正确。
- `invalid_query_is_rejected_before_spawn`：空查询、limit 0/MAX、空模式、
  NUL 全部 `InvalidQuery`。
- `repository_and_executable_errors_are_classified`：非仓库目录、缺失路径 →
  `NotARepository`；空仓库 → 空结果；缺失 git → `GitNotFound`；损坏对象 →
  `ProcessFailed`。
- `pre_cancelled_token_returns_cancelled_without_spawning`：预取消令牌用缺失
  git 二进制证明未 spawn。
- `argv_is_exact_and_never_shell_concatenated`：完整 argv 精确断言（含 shell
  元字符、空格、tab、多路径、`--all`、`--max-count=limit+1`、
  `--fixed-strings`/`--extended-regexp`），并用含引号/分号/空格的提交消息与
  路径做真实执行验证。
- `scheduler_background_search_delivers_hits`：经 `task_scheduler::Scheduler`
  后台执行并流式回调命中。
- `cancel_mid_search_returns_quickly_and_kills_git_tree`：真实 fast-import
  种子仓库（50,000 提交）全历史 pickaxe 扫描，确认 git 进程启动后 100ms
  取消 → 快速返回 `Cancelled`，按唯一 marker 查询无残留 git 进程。

`tests/repo_1m.rs`（`#[ignore]`，需要夹具，5 项全绿）：作者、消息 grep、消息
grep+路径过滤、`-S` pickaxe、直接取消（延迟/无残留）、Scheduler 后台取消
（延迟/无残留）。普通 CI 无 repo-1m 夹具，不会运行这些测试，仅编译检查。

## 验证与边界

- `cargo test -p history-search`：13 项 e2e + 3 项单元测试 + doctest 全绿。
- `cargo clippy -p history-search --all-targets -- -D warnings`：全绿。
- `cargo +1.99.1 fmt -p history-search -- --check`：全绿（本机 stable 缺
  rustfmt）。
- `cargo build --release -p history-search`：成功。
- 未验证 / 范围外：UI 搜索面板与结果虚拟列表（后续 UI issue）；本机未直接
  验证 Linux/macOS（由 PR CI 三平台门禁覆盖）；不跟随重命名（未传
  `--follow`），不搜索提交正文以外的 tree/blob 元数据；不修改既有 crate、
  根 `Cargo.toml`、`docs/`、`LICENSE`。
