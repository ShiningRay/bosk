# 架构

Bosk 的分层目标与 [plan.md](plan.md) §6.1 一致：**UI 框架可替换、Git 引擎与视图解耦、耗时操作离开 UI 线程、大列表虚拟化**。本页描述当前仓库的实际实现与依赖关系；与早期规划有差异的地方在文中明确标注。

## 1. 分层总览

```text
┌──────────────────────────────────────────────────────────────────────────┐
│ UI Layer (GPUI 0.3.0 + GPUI Kit 1.2.0)                                   │
│  ui-workbench：WorkbenchView / DockArea / Sidebar / Commit Graph /        │
│                Diff / Status / Commit / Conflict / PR / Preferences /    │
│                Notification Center / My Work / Signing / Identity        │
│  ui-graph、ui-diff：Phase 0 独立验证 bin                                  │
│  app：Phase 0 Day 1–2 IME 冒烟壳（非正式入口）                             │
├──────────────────────────────────────────────────────────────────────────┤
│ ViewModel / Session Layer（无 gpui 依赖）                                 │
│  viewmodels：RepoSession / CommitListModel / DiffModel / 限频通知          │
│  ui-workbench::commit_graph::CommitGraphSession：每仓库标签的 UI 侧会话    │
├──────────────────────────────────────────────────────────────────────────┤
│ Git Engine / 纯逻辑层                                                     │
│  git-engine：GitEngine 读 trait + gix 实现 + cat-file 池 + status +        │
│              remote 执行器（fetch/pull/push）                             │
│  git-write：系统 git CLI 写路径（stage/commit/branch/merge/rebase/        │
│             stash/tag/reflog/写安全）                                     │
│  diff-core：patch 解析 + imara-diff 行/词 diff + 暂存 patch 构造           │
│  git-graph：窗口化泳道布局状态机                                           │
│  conflict：三方冲突分析、逐 hunk 解决、显式 apply/stage/continue/abort     │
├──────────────────────────────────────────────────────────────────────────┤
│ 辅助 / 集成层（纯逻辑或后台服务，多数无 UI 依赖）                           │
│  task-scheduler、watcher、workspace-scan、batch-engine、sync-scheduler、   │
│  github、signing、identity、blame、file-history、history-search、          │
│  crash-reporting                                                         │
└──────────────────────────────────────────────────────────────────────────┘
```

设计要点：

- **读多写少分离**：读路径以 `gix` + 长驻 `git cat-file --batch` 进程池为主；所有写操作（add/commit/checkout/merge/rebase/stash/tag/push/pull/fetch）100% 走系统 `git` CLI 子进程，参数以独立 argv 数组传递，绝不拼 shell 字符串，以继承用户的 hooks、GPG/SSH、credential helper、LFS、submodule 等配置。
- **不押注单一库**：`GitEngine` trait 对外不暴露任何 `gix` 类型；`GixEngine` 不实现写 trait，读引擎在类型系统上不可能产生写副作用。
- **零主线程 IO**：所有 git 子进程、网络请求、文件扫描、日志/凭据读取都在后台线程或 `task-scheduler` 工作线程执行；主线程只通过快照 revision 轮询与限频 `cx.notify()` 更新 UI。
- **可取消**：后台任务可挂 `CancelToken`；切换 commit/文件、切换标签、关闭窗口时旧任务被取消并终止整棵 git 进程树（Unix 进程组 / Windows `taskkill /T /F` 或 Job Object）。
- **虚拟化纪律**：`ui-workbench` 中超过 `MAX_NON_VIRTUAL_ROWS = 100` 行的列表必须走 `virtual_list` 封装的 GPUI Kit 虚拟容器（`crates/ui-workbench/src/lib.rs`、`virtual_list.rs`），禁止把大集合直接铺进 `div().children(...)`。

## 2. crate 依赖关系

依赖只列同仓库 path 依赖（第三方依赖见各 crate `Cargo.toml`）。箭头 `A --> B` 表示 A 依赖 B。

```mermaid
flowchart TD
  subgraph UI["UI 层"]
    UWB["ui-workbench"]
    UIG["ui-graph"]
    UID["ui-diff"]
    APP["app (bosk-app)"]
  end

  subgraph VM["ViewModel / Session"]
    VMS["viewmodels"]
  end

  subgraph CORE["Git Engine / 纯逻辑"]
    GE["git-engine"]
    GW["git-write"]
    GG["git-graph"]
    DC["diff-core"]
    CF["conflict"]
  end

  subgraph AUX["辅助 / 集成"]
    TS["task-scheduler"]
    WT["watcher"]
    WS["workspace-scan"]
    BE["batch-engine"]
    SS["sync-scheduler"]
    GH["github"]
    SG["signing"]
    ID["identity"]
    BL["blame"]
    FH["file-history"]
    HS["history-search"]
    CR["crash-reporting"]
  end

  UWB --> VMS
  UWB --> GE
  UWB --> GW
  UWB --> GG
  UWB --> DC
  UWB --> CF
  UWB --> TS
  UWB --> WT
  UWB --> GH
  UWB --> BE
  UWB --> SG
  UWB --> ID

  UIG --> GE
  UIG --> GG
  UID --> DC

  VMS --> GE
  VMS --> TS

  GW --> GE
  GW --> CF
  GW --> SG

  CF --> DC

  BE --> GE
  BE --> TS
  BE --> WS

  SS --> BE
  SS --> GE
  SS --> TS

  BL --> TS
  FH --> TS
  HS --> TS
```

文本版（无 `app`，它只依赖 GPUI 三件套，未连接业务 crate）：

```text
ui-workbench --> viewmodels, git-engine, git-write, git-graph, diff-core,
                 conflict, task-scheduler, watcher, github, batch-engine,
                 signing, identity
ui-graph     --> git-engine, git-graph
ui-diff      --> diff-core
viewmodels   --> git-engine, task-scheduler
git-write    --> git-engine, conflict, signing
conflict     --> diff-core
batch-engine --> git-engine, task-scheduler, workspace-scan
sync-scheduler --> batch-engine, git-engine, task-scheduler
blame        --> task-scheduler
file-history --> task-scheduler
history-search --> task-scheduler
(无同仓 path 依赖：git-graph, diff-core, watcher, github, signing, identity,
 workspace-scan, crash-reporting, app)
```

> 说明：`workspace-scan`、`sync-scheduler`、`blame`、`file-history`、`history-search`、`crash-reporting` 目前没有 UI 消费者（`sync-scheduler` 不经 `ui-workbench` 启动；`crash-reporting` 未在入口安装；`blame`/`file-history`/`history-search` 仅有核心 API）。`batch-engine` 依赖 `workspace-scan` 的类型用于从扫描结果显式选择任务集合，但 Workbench 尚未提供批量 UI。逐项现状见 [features.md](features.md)。

## 3. 关键数据流

### 3.1 Commit Graph

```text
repo --(gix walk / commit-graph cutoff)--> git-engine::stream_commits
     --chunk (有界通道)--> viewmodels::CommitListModel（不可变快照 + revision）
     --限频通知--> ui-workbench::commit_graph::CommitGraphSession / GraphShared
     --每帧--> GPUI 虚拟 List + git-graph::GraphBuilder::push -> LaneRow -> canvas
```

- 默认加载窗口 `COMMIT_GRAPH_WINDOW = 100_000`；后台线程按块产出，每轮聚合只 `notify` 一次（`crate::commit_graph` 泵 12ms 轮询）。
- 默认排序为提交时间新→旧流式优先队列（等价 `Sorting::ByCommitTime`）；时钟倒流仓库可能出孤泳道，属已知取舍（`git-engine` 模块文档）。
- 选中提交经 `SelectionHub` 广播给 Diff 面板；Sidebar 经 `JumpHub` 请求跳转（窗口内命中直接滚动，窗口外分支/标签名经 `list_refs` 解析后仍不在窗口则提示）。
- 签名徽标由独立后台任务读取 `git log --format=%G?`（`signing_ui::load_row_signatures`）合并进行快照；PR 徽标来自该标签的 `PrHub` 快照。

### 3.2 Diff

```text
选中 commit -> SelectionHub -> DiffPanelView 泵
  -> 调度器任务 1：git diff-tree -r --numstat -M -z -> parse_numstat_z -> 文件列表
  -> 调度器任务 2：git diff-tree -p -M -U3
       -> diff-core::parse_patch（统计/降级判定）
       -> GPUI Kit DiffFile::parse（渲染结构）-> DiffState::set_files
```

- 两条流水线各挂一个 `viewmodels::DiffModel`（`LatestSlot` epoch）：快速切换时新请求使旧 epoch 失效并取消旧任务句柄，旧结果到达也不投递。
- 大 diff 降级阈值：patch 总量 > 20 MiB → `PatchContent::TooLarge`，转入按文件惰性加载；单行 > 20k 字符 → 纯行 diff；二进制文件不发子进程、直接提示（常量见 `crates/ui-workbench/src/diff_view.rs`）。
- 解析/渲染数据来自系统 `git diff-tree`（argv 数组 + `GIT_TERMINAL_PROMPT=0`），因为 `GitEngine` 读 trait 不提供递归树 diff 的 rename/二进制检测语义。

### 3.3 Status 与 watcher

```text
watcher::watch_repo(repo) --800ms 防抖合并 ChangeBatch--> StatusHub 监听线程
status 刷新线程：GitEngine::status()（默认 StatusImpl::Gix，可切 GitCli）
  -> StatusEntry[] -> StatusViewData -> FlatRow -> virtual_list
```

- 仅在活动标签启动 watcher；切标签停止旧监听并 join 线程，新标签启动监听。
- Status 面板与 Commit 面板共享同一 `CommitGraphSession` 的 status 快照；Status 暂存/取消暂存后两边同步刷新，Commit 成功后会刷新 status、refs 并重载提交列表。
- `git-engine::status` 提供两套实现（gix status 平台 / 系统 `git status --porcelain=v2 -z`），映射到同一 `StatusEntry` 模型；基准结论为 gix 更快且字段一致，故默认 gix，`status_with(StatusImpl)` 可切换。

### 3.4 写路径与安全

- `git-write` 统一实现：暂存/取消暂存（`add -A -- <paths>` / `restore --staged` / unborn HEAD 回退 `reset`）、提交/Amend（临时文件 `-F`、`GIT_EDITOR=true`、绝不 `--no-verify`）、分支管理（创建/删除/重命名/checkout，脏工作区与 worktree 占用保护）、merge/rebase（含交互式 todo rebase）、stash/tag、reflog list/show/reset、`index.lock` 预检与退避重试（不自动删除他人的锁）。
- 提交失败（钩子拒绝 / 签名失败 / git 失败）保留草稿；签名失败分类提示，绝不自动降级为未签名。
- 冲突解决：`conflict` 以 index stage 1/2/3 为权威读取三方内容（默认 ≤ 512 KiB 保护），`analyze_three_way` 生成稳定 hunk；`apply_resolved_file` 只写工作区，`stage_resolved` 才 `git add -- path`，`continue_operation` / `abort_operation` 是独立显式动作。rebase 的 stage 2/3 语义由 `side_labels` 显式标注，不偷偷交换 ours/theirs。
- Remote（`git-engine::remote`）：argv 数组、`--progress` 流式进度、取消/超时终止进程树、`GIT_TERMINAL_PROMPT=0`、临时 `GIT_ASKPASS` 桥回调主程序、错误文本统一 `redact_url_credentials`；凭据可经 `keyring` 存 OS keychain。SSH 认证继承系统 ssh-agent / `SSH_ASKPASS`。
- 批量引擎（`batch-engine`）：每仓库互斥 + 每 gitdir（含 linked worktree 共享 commondir）串行锁、全局并发上限（默认 6）、可取消句柄、33ms 限频事件批流（≤30 次/秒）、每主机凭据 single-flight；安全红线：不删除（无 prune/delete/force/drop/clear/clean/reset/rm）、不隐式 force-push、不触碰请求集合之外的仓库。Quick Sync 顺序固定为：脏工作区 → 命名 stash（`autobak:<时间戳>`，状态落 `<gitdir>/bosk-sync-state`）→ `pull --rebase` → 仅本地领先才 push（被拒 fetch→rebase 重试≤2 次，绝不 force）→ `stash pop`；rebase 冲突不 pop stash。推送自动同步（#60）独立于 Quick Sync，默认策略见 `batch-engine` 文档。

### 3.5 GitHub / 签名 / 身份

- **github**：`auth`（OAuth Device Flow 状态机、Fine-grained PAT 校验、`gh auth token` 导入）、`client`（REST/GraphQL、ETag 条件请求缓存、rate limit 分类）、`host`（github.com / GHE）、`models`、`pr_ops`、`notifications`、`my_work`、`checks`、`links`、`branch_cleanup`、`store`（keyring）、`secret`（token `Debug`/`Display` 脱敏）。所有写 API 只在 UI 对话框显式确认后调用，不自动重试；token 不进 URL/日志/错误/settings JSON。
- **signing**：GPG/SSH key 发现、`allowed_signers` 幂等维护、`git config` 读取与 plan/apply、本地 `%G?` / `verify-commit` 解析；`git-write` 用其参数 helper（`-S` / `--no-gpg-sign` / `-s`）与失败分类。
- **identity**：profile 解析优先级为仓库显式绑定 > 目录规则 > remote URL 规则 > 默认 profile；`git_overrides`/`git_environment` 支持 app 内部子进程注入（不写用户配置）；全局 gitconfig 只在显式 `apply_include_if_sync` 时修改自己标记的块，可 revert；identities/settings 只存 key 路径，不存私钥/passphrase。
- **ui-workbench** 中 `PrHub` / `MyWorkHub` 的 token 均在后台线程从 keychain 读取后交给 `GitHubClient`，不进入 UI 状态或错误文案。

### 3.6 调度、监听与日志

- **task-scheduler**：零第三方依赖的 std 线程池（优先级队列、panic 隔离）、`TaskHandle`（cancel / drop 即取消 / detach）、`LatestSlot`（最新任务模式）、带取消的子进程辅助（终止进程树）、`Throttle`/`Notifier`（默认 16ms 窗口 ≈ ≤60 次/秒）。注意：实际实现未引入 tokio/smol，与 plan.md §6.1 提到的候选运行时不同，属标准库方案。
- **watcher**：`notify` 9.0.1（精确锁定），默认 800ms 防抖，事件分类 `Refs` / `Index` / `Worktree` / `Noise`，排除 `.git/objects/**`、`*.lock`、构建噪音目录；路径级缓存失效 `CacheInvalidator`。
- **crash-reporting**：纯 std，日志按大小轮转（默认 `bosk.log`，1 MiB × 3）、写前统一 `Redactor`（URL 凭据、Authorization Bearer/Basic/Token、`ghp_`/`gho_`/`github_pat_`/`sk-`/`AKIA` 等前缀、敏感键值、PEM 私钥块）；`install_panic_hook` 链式调用原 hook 并写脱敏 `crash-<timestamp>.txt`。当前尚未在应用入口 `init` / 安装。

## 4. 持久化与状态

| 数据 | 位置 | 写入方 |
| --- | --- | --- |
| 工作台布局（标签 + Dock） | `<state-dir>/workbench-layout.json` | `ui-workbench::state::LayoutStore`（临时文件 + rename） |
| 用户设置 | `<state-dir>/settings.json` | `ui-workbench::settings::SettingsStore` |
| 仓库级设置覆盖 | `<repo>/.git/bosk-settings.json` | 同上（仅 `repo_scoped_keys` 白名单键） |
| 身份档案与规则 | `<state-dir>/identities.json` | `identity::IdentityStore` / `ui-workbench::identity_ui` |
| Git 签名配置 | 用户或仓库 `git config` | 仅在 Signing 页显式确认 plan 后写入 |
| 身份 includeIf 同步 | `~/.config/bosk/identities/<profile>.gitconfig` 与 `~/.gitconfig` 的 includeIf 块 | 仅在 Identities 页开启开关并显式 apply 后写入，可 revert |
| Quick Sync 状态 | `<gitdir>/bosk-sync-state` | `batch-engine::sync`（UI 当前只读） |
| 定时 fetch / 更新配置与状态 | `<state-dir>/fetch-schedule.json`、`fetch-status.json`、`update-status.json` | `sync-scheduler`（尚未被入口启动） |
| 日志 / 崩溃报告 | `<state-dir>/logs/`、`<state-dir>/crashes/` | `crash-reporting`（尚未被入口接线） |

默认 `<state-dir>` 见 [getting-started.md](getting-started.md) §3.2。设置合并优先级：内置默认 < 用户 `settings.json` < 仓库 `.git/bosk-settings.json`。敏感键（`token` / `api_key` / `apikey` / `secret` / `password` / `credential`）写入 JSON 层直接被拒绝；GitHub token 只存 OS keychain。

## 5. 与 docs/plan.md 的对应

| plan.md | 主题 | 当前实现 |
| --- | --- | --- |
| §6.1 | 总体分层架构 | UI（GPUI/GPUI Kit）→ ViewModel/Session → Git Engine → 辅助层；实际 crate 见上文与 README 表。未引入 tokio/smol，用 `task-scheduler` 的 std 线程池。 |
| §6.2 | 三层混合 Git 引擎 | `gix` 读 + `git cat-file --batch` 进程池 + 系统 git CLI 写 + `imara-diff` 行/词 diff；`git-engine` / `diff-core` / `git-write`。 |
| §6.3 | 核心视图与性能设计 | 窗口化泳道 `git-graph`；Diff 取消旧任务（`LatestSlot` epoch）、大 diff 降级；异步纪律：后台线程 + 聚合 + 限频 notify；GPUI 依赖精确锁定 + 根 `[patch.crates-io]`。 |
| §6.4 | 性能预算 | 已有 bench 入口：`ui-workbench` 的 `--bench` / `--diff-bench` / `--sidebar-bench` / `--status-bench`、`ui-diff --auto-bench`、`ui-graph --bench`、`git-engine` examples（`stream_bench` / `cat_file_bench` / `status_bench`）；历史基准数字记录在 PR 报告与各 crate README，未作为 CI 性能门禁自动断言。 |
| §7 Phase 0 | 技术验证 Spike | `app` 冒烟壳、`ui-graph`、`ui-diff`、`git-graph`、`diff-core`、`git-engine` 初版、`tools/bench-gen`、三平台 CI 门禁。 |
| §7 Phase 1 | 只读闭环 | `viewmodels`、`task-scheduler`、`watcher`、`workspace-scan`、`git-engine` status、`ui-workbench` 壳层 + Sidebar/Commit Graph/Diff/Status + 设置系统。 |
| §7 Phase 2 | 写操作闭环 | `git-write`（#24/#25/#26/#28/#30/#31/#112）、`conflict`（#29）、`signing`（#69）、`identity`（#70）、`batch-engine`（#51/#52）、`sync-scheduler`（#61/#60）、`github` 写操作（#67）；UI 已接入 Status 暂存、Commit/Amend、冲突面板、签名/身份/PR/Quick Sync 冲突横幅。 |
| §7 Phase 3 | 性能硬化与桌面体验 | 已部分实现：`blame`/`file-history` 核心、`crash-reporting` 核心、PR/签名/身份 UI；未实现：命令面板、Vim 键位、内嵌 PTY 终端、LFS/凭据助手 UI、多窗口、主题定制、安装包/签名/公证/自动更新。 |
| §7 Phase 4 | 公测与 1.0 | 已部分实现：`history-search` 核心（#44）、GitHub 认证/PR/通知/My Work（#65–#68）、本文档与快捷键速查表（#56）；未实现：GitLab、插件/外部编辑器、自动更新灰度。 |
| §8 R2/R3/R4/R5/R6 | 风险控制 | R3 虚拟列表规则（`virtual_list`）；R4 暂存 648 例黄金测试；R5 `GIT_TERMINAL_PROMPT=0` + ASKPASS + 超时/取消 + 进程树终止；R6 `cargo-deny` + `scripts/check-r6-source-refs.sh` + 仅允许 `zed-industries/gpui`/`gpui-kit` 与根 `[patch]` 中 calloop/khronos-egl。R2 Linux/macOS UI 真机仍为人工清单/占位 job。 |
| §10.1–§10.16 | 多仓库工作台功能方案 | §10.1 多标签 + Dock 布局已接入；§10.2 扫描核心已实现（UI 未接线）；§10.3 submodule/worktree 识别在 `workspace-scan`（管理 UI 未做）；§10.4/§10.5 批量引擎与 Quick Sync 核心已实现（UI 未接线）；§10.6/§10.7 AI 未实现；§10.8–§10.9 安全不变量与脱敏；§10.10 拖拽打开未实现；§10.11/§10.12 定时更新与定时 fetch 核心已实现（UI 未接线）；§10.13 设置体系已接入；§10.14 GitHub 集成已接入大部分；§10.15 签名与 GitHub Verified 已接入；§10.16 身份 profile 已接入。 |

## 6. 已知架构边界与缺口

1. **`app` 不是正式入口**：正式工作台入口是 `ui-workbench` 的 `main.rs`；`app` 仍只是 Phase 0 IME 冒烟窗口，未接入日志、崩溃报告、单实例、更新器等。
2. **核心 crate 与 UI 的接线未完成**：`sync-scheduler`、`crash-reporting`、`blame`、`file-history`、`history-search` 无 UI/入口消费者；`batch-engine` 与 `git-engine::remote` 的批量/远端 UI 未接入；`workspace-scan` 未接入 Workbench 的打开/扫描流程。
3. **Workbench Diff 只读**：行/hunk 暂存引擎虽在 `diff-core` 完成并经 648 例黄金测试，但 Workbench 面板只展示只读 Diff；UI 暂存仅覆盖 Status 面板的整文件操作。
4. **Quick Sync 冲突收尾未闭合**：冲突面板 Continue 只调用 `conflict::continue_operation`，不触发 `batch-engine::continue_sync` 的 push/stash pop 收尾（见 `crates/ui-workbench/src/conflict_panel.rs` 模块文档）。
5. **平台 UI 真机未验证**：编译与测试覆盖三平台，但桌面 UI 真机验证仅 Windows；Linux Wayland/X11、IME、分数缩放与 macOS 真机为人工清单。
6. **性能预算不是 CI 门禁**：bench 命令与报告存在，但性能开销的自动断言未接入 CI。
