# 快速上手

本页面向首次运行 Bosk 的用户：安装与构建、首次运行、打开仓库，以及「查看历史 → Diff → Status → 暂存 → 提交 → pull/push」的基本工作流。规划与设计背景见 [plan.md](plan.md)，逐项功能现状见 [features.md](features.md)。

> 当前 Bosk 处于开发阶段：没有安装包，需从源码构建；主要入口是 `ui-workbench`。部分能力只有核心 crate（UI 未接线），下文会明确标注。

## 1. 前置条件

| 组件 | 要求 / 说明 |
| --- | --- |
| Rust | 工具链由 `rust-toolchain.toml` 固定为 **stable**（不要求 nightly）。当前开发机验证版本：`rustc 1.101.0`、`cargo 1.102.0`。`rustfmt`、`clippy` 随 CI 使用，建议 `rustup component add rustfmt clippy`。 |
| 系统 Git | 必须已在 `PATH` 上。Bosk 的写操作 100% 通过系统 `git` CLI（保留 hooks、GPG、SSH agent、credential helper、LFS 等）；验证环境为 Git for Windows 2.55.0.windows.3，Linux/macOS CI 使用 runner 自带 git。 |
| 平台依赖（Linux） | 构建 GPUI 需要系统库：`pkg-config`、`libxkbcommon-dev`、`libxkbcommon-x11-dev`、`libwayland-dev`、`libxcb1-dev`、`libx11-dev`、`libegl1-mesa-dev`、`libgl1-mesa-dev`、`libfontconfig1-dev`、`libfreetype-dev`（与 `.github/workflows/ci.yml` 一致）。 |
| 平台依赖（Windows） | `rust-toolchain.toml` 使用 `stable`，在 Windows 上解析为 `stable-x86_64-pc-windows-msvc`，需要 MSVC / VS 2022 链接器。 |
| 可选工具 | `gh` CLI（Preferences 可从 `gh auth token` 导入 GitHub token）；`gpg` / `ssh-keygen`（提交与标签签名）。 |

## 2. 获取源码与构建

```sh
git clone https://github.com/ShiningRay/bosk.git
cd bosk

# 确认进入 stable 工具链
rustup show

# 构建整个 workspace（首次构建 GPUI 依赖树耗时较长）
cargo build --workspace
```

release 构建：

```sh
cargo build --release -p ui-workbench
```

> **Windows 行尾提示**：仓库没有 `.gitattributes`，若 `core.autocrlf=true`（Git for Windows 常见默认），工作区会检出为 CRLF、索引存 LF。开发与测试夹具建议固定 `git config core.autocrlf false`（或在仓库/全局配置 `.gitattributes`），避免 diff 噪声与暂存测试的行尾差异。Bosk 自身组装暂存 patch 时固定使用 `core.autocrlf=false`。

## 3. 首次运行

### 3.1 启动 Workbench

```sh
cargo run -p ui-workbench -- /path/to/repo-a /path/to/repo-b
```

- 位置参数：要打开的仓库路径，可多个；一个仓库一个标签页（重复路径自动去重）。
- 可选参数：
  - `--state-dir <dir>`：指定状态目录（布局与设置 JSON 的存放位置；缺省为平台应用数据目录下的 `bosk/`）。
  - 验证/基准模式：`--bench`、`--diff-bench`、`--sidebar-bench`、`--status-bench`、`--conflict-demo`（均使用临时状态目录，不污染真实布局；参数细节见 [contributing.md](contributing.md)）。
- 启动恢复语义（`WorkbenchView::new`）：
  1. 命令行给了仓库 → 标签列表 = 命令行仓库；同名路径会复用已保存的 Dock 布局；
  2. 没给仓库且存在可用布局、且设置 `General → 记住标签页与布局` 开启（默认开启）→ 恢复上次的标签列表、活动标签与每签布局；
  3. 都没有 → 尝试 `default_repos()` 中的默认候选路径（源码中目前是 Windows 开发机路径 `C:\Users\ShiningRay\bench-fixtures\repo-1m` 与 `C:\Users\ShiningRay\projects\bosk`，存在性过滤后可能为空）。**首次使用请显式传仓库路径**。
- 当前**没有**应用内的「打开文件夹 / 克隆仓库 / 系统拖拽打开」入口（尚未实现）；要打开新仓库请通过命令行传入，或经 GitHub PR 面板的 checkout / worktree 操作（成功后会在 Workbench 打开对应标签）。标签也没有关闭/新增按钮。

### 3.2 状态目录

默认状态目录（`state::default_state_dir`）：

| 平台 | 默认路径 |
| --- | --- |
| Windows | `%APPDATA%\bosk` |
| macOS | `~/Library/Application Support/bosk` |
| Linux | `$XDG_CONFIG_HOME/bosk`，未设置时为 `~/.config/bosk` |

常用文件：

| 文件 | 用途 | 现状 |
| --- | --- | --- |
| `<state-dir>/workbench-layout.json` | 标签列表、活动标签与每标签 Dock 布局（schema version 1） | 已接入，400ms 去抖原子写入 |
| `<state-dir>/settings.json` | 用户级设置（扁平 key → JSON 值） | 已接入 |
| `<repo>/.git/bosk-settings.json` | 仓库级覆盖（仅白名单键，如 `identity.profile`） | 已接入 |
| `<state-dir>/identities.json` | 身份 profile / 规则 / 同步设置（只存 key 路径，不存私钥） | 已接入 Preferences → Identities |
| `<state-dir>/fetch-schedule.json`、`fetch-status.json`、`update-status.json` | 定时 fetch / 定时更新配置与状态 | `sync-scheduler` 核心已实现，**未接入 Workbench** |
| `<gitdir>/bosk-sync-state` | Quick Sync 守护状态（供恢复/冲突面板读取） | `batch-engine` 核心写入；UI 仅冲突面板读取横幅 |
| `<state-dir>/logs/`、`<state-dir>/crashes/` | 日志与崩溃报告默认目录（`crash-reporting` helper） | 核心已实现，**应用入口尚未接线** |

重置布局或设置：关闭应用后删除对应 JSON 文件，或用 `--state-dir` 指向空目录启动。

### 3.3 首次界面速览

- **顶部标签条**：仓库标签（点击或 `Ctrl/Cmd+1..9` 切换）、未读通知计数按钮（通知）、My Work 收件箱按钮、`Preferences` 按钮；右侧提示 `Ctrl+1..9 切换标签`。
- **左侧 Dock**：Sidebar（本地分支 / 远程分支 / 标签分组树、过滤搜索、右键菜单）。
- **中间**：Commit Graph 标签页；PR 面板可切换到中间区域（GitHub 连接后使用）。
- **底部 Dock**：Diff、Status、Commit（提交/Amend）、Conflict（冲突解决）等面板页签。
- **底部状态栏**：活动标签仓库的生效身份与来源（`Identity: ...`）。
- **Preferences**：`Ctrl+,`（macOS `Cmd+,`）或标签条按钮打开，含 General / Git / Commit Signing / Identities / Accounts & Profiles / External Tools / Appearance / Repository / Advanced 共 9 页。

### 3.4 其他开发/验证 bin

```sh
# Phase 0 Diff 切片：合成 2k/50k 行 patch 或加载真实仓库 diff
cargo run -p ui-diff -- --sample 2k
cargo run -p ui-diff -- --repo /path/to/repo --mode split

# Phase 0 Commit Graph 切片：流式列表 + 泳道 + 跳转
cargo run -p ui-graph -- /path/to/repo --count 10000

# Phase 0 Day 1–2 IME 冒烟壳（只有一个窗口 + 文本框）
cargo run -p bosk-app
```

这些是开发验证入口，不是完整产品界面。

## 4. 基本工作流

### 4.1 打开仓库

通过命令行传入一个或多个仓库路径（见 3.1）。多个仓库各自有独立标签与 Dock 布局，可用 `Ctrl/Cmd+1..9` 切换，或点击标签。

### 4.2 查看历史（Commit Graph）

- 打开标签后，后台流式读取提交（默认加载窗口上限 `COMMIT_GRAPH_WINDOW = 100_000` 条），主线程只接收聚合后的快照并限频重绘。
- 每行显示泳道图、短 hash、分支/标签装饰、PR 状态徽标、签名徽标、提交标题（`#123` 会按当前仓库的 GitHub remote 渲染为可点击链接，已连接/已识别 remote 时）、作者与时间。
- 顶部输入框支持按 **hash 前缀 / 分支名 / 标签名** 回车跳转：
  - hash 仅能在已加载窗口内命中，未命中会提示「不在已加载窗口」；
  - 分支/标签名会先查已加载窗口内的 ref 装饰，再后台调用 `list_refs` 解析 tip；tip 仍在窗口外则同样提示。
- 当前没有「滚动到顶部自动补拉更早历史」的懒加载（`General → 懒加载历史` 仅为存储占位）。

### 4.3 查看 Diff

- 在 Commit Graph 选中一条提交，底部 Diff 面板加载变更文件列表与 patch（`git diff-tree` 子进程，流式/有界读取）。
- 支持 Split / Unified 切换、展开/折叠上下文、`↑ 变更` / `↓ 变更` 跳转、文件列表联动。
- 大 diff 会降级：patch 总量超过 20 MiB 转入惰性模式（先看文件列表，点选文件再按需拉单文件 patch）；含超过 20k 字符超长行时降级为纯行 diff；二进制文件只显示提示卡。
- **Workbench 的 Diff 面板是只读的**：行/hunk 暂存引擎在 `diff-core` 已完整实现（`ui-diff` 有行选区暂存演示），但尚未接入 Workbench 的 Diff 面板。

### 4.4 查看 Status 并暂存

- Status 面板由每标签的 `watcher` 驱动：`.git` 状态文件或工作区变化经 800ms 防抖合并后触发后台重扫；也可点「刷新」。
- 列表分为 **未解决冲突（Unmerged）**、**已暂存（Staged）**、**未暂存（Unstaged）**、**未跟踪（Untracked）** 四组；同一文件可同时出现在 Staged 与 Unstaged（如 `MM`），rename/copy 显示 `旧路径 → 新路径`。
- 每行右侧有显式按钮：已暂存行「取消暂存」，未暂存/未跟踪/未解决冲突行「暂存」；工具栏有「全部暂存」与「全部取消暂存」。
- 写操作经 `git-write` 在后台线程执行，失败（如 `index.lock` 冲突）显示红色错误条并可重试；不会自动删除他人的 `index.lock`。
- 当前 UI 只做**整文件**暂存/取消暂存；按 hunk / 行暂存尚未接入 UI。

### 4.5 提交 / Amend

- 底部 Commit 面板左侧显示已暂存文件列表（复用 Status 快照），右侧是多行提交信息编辑框。
- 选项 chips：`Amend 上一提交`、`允许空提交 allow-empty`、签名三档（`默认` / `是 -S` / `否 --no-gpg-sign`）。
- 点击「提交」/「Amend 提交」后在后台执行 `git commit`（消息经临时文件 `-F` 传入，`GIT_EDITOR=true`，**绝不附加 `--no-verify`**）。
- 成功：显示新 `oid` 与 git 实际写入的最终提交信息（hooks 改写后），并刷新 Status、Sidebar refs 与 Commit Graph。
- 失败：展示错误与钩子输出（可滚动），**保留草稿**；草稿按仓库路径保存在内存 Global 中，切换标签/仓库/布局恢复后不丢（退出进程后不持久化）。
- 当前没有自定义 author、提交模板 UI 或内置编辑器。

### 4.6 Pull / Push（当前未接入 UI）

**Workbench 目前没有 fetch / pull / push 按钮或批量同步界面。** 相关能力在核心 crate 中已实现：

- `git-engine::remote::GitRemote`：fetch / pull / push 子进程执行器，支持流式进度、取消/超时（终止进程树）、`GIT_TERMINAL_PROMPT=0` + `GIT_ASKPASS` 凭据桥、OS keychain 存储。
- `batch-engine`：批量操作计划（Fetch/Pull/Push/Sync/Status/Stash）、预检、每 gitdir 锁、并发与结果 CSV，以及 Quick Sync 守护状态机（stash → pull --rebase → push（不 force）→ stash pop）。
- `sync-scheduler`：定时 fetch / 定时更新（FetchOnly / QuickSync）+ 推送时自动同步策略核心。

在 UI 接线完成前，日常 pull/push 请直接在终端用 `git pull` / `git push`；随后 Status 面板会经 watcher 自动刷新。

### 4.7 处理冲突

- 若你通过终端执行 merge / rebase / cherry-pick / revert 遇到冲突，Workbench 顶部会出现冲突横幅，底部 Conflict 面板可打开。
- 冲突面板以 `conflict` crate 的 index stage 1/2/3 三方内容为权威来源，渲染 diff3 三方视图（rebase 下按「当前(HEAD/upstream)」/「传入(rebase 源)」标注），支持逐 hunk 选择 Ours / Theirs / Both / Manual 或全取一侧。
- 所有动作都是显式的：「写入工作区（不暂存）」只写工作区；「标记已解决（git add）」才会 stage；「Continue」「Abort」需手动点击；不会自动 add / continue。
- Quick Sync 产生的冲突会在面板顶部显示横幅（只读取 `<gitdir>/bosk-sync-state`）；当前 Continue 只调用 `conflict::continue_operation`，**尚未**接回 `batch-engine::continue_sync` 的 push / stash pop 收尾。

### 4.8 连接 GitHub 与使用 PR 面板

1. 打开 Preferences → **Accounts & Profiles**。
2. 选择一种连接方式：
   - **OAuth Device Flow**：需要先配置 OAuth App `client_id`（`Accounts & Profiles → GitHub host 与 OAuth App → OAuth App client_id`，或环境变量 `BOSK_GITHUB_CLIENT_ID`；仓库不内置真实 client_id，未配置时无法发起 Device Flow）；
   - **Fine-grained PAT**：输入 token，校验 `GET /user` 后写入 OS keychain；
   - **导入 `gh` CLI token**：读取 `gh auth token` 并校验。
3. token 只存 OS keychain；`settings.json` 只写 host / login / auth method 元数据。
4. 连接后在仓库标签使用 PR 面板：Open / Draft / Merged / Closed 过滤、PR 列表与详情、checks、PR diff、分支↔PR 徽标、手动刷新（自动刷新 60s 限频）。
5. PR 写操作（新建 PR、评论、审核、行内评论/suggestion、编辑元数据、合并三策略、关闭、rerun checks、删除本地分支、checkout PR、在 worktree 中打开）都需要在对话框中显式点击确认；服务端拒绝（分支保护、必需 checks、冲突、权限、rate limit）会分类展示，不绕过、不 force。
6. 顶部「通知」打开应用内通知中心：轮询已打开仓库标签的 open PR 状态变化（review requested / approved / changes requested / checks failed，默认 20s 限频），支持全部已读、未读计数徽标。**系统级 OS toast 未实现**，只做应用内通知中心与徽标。
7. 顶部「My Work」打开跨仓库收件箱：单次 GraphQL 拉取我的 PR / 待我 review / assigned，按 All / 等筛选分类（30s 自动刷新限频），点击条目可切换到对应仓库标签并打开 PR（目标仓库未打开时给出提示）。

### 4.9 配置提交签名

Preferences → **Commit Signing**：

- 选择作用域（全局或仓库级 `git config --local`）、签名格式（off / openpgp / ssh）、是否默认签提交/标签；
- 扫描 GPG secret keys 或 `~/.ssh/*.pub`，维护 `allowed_signers` 文件；
- 所有 git config 修改先生成 **plan 预览**，点击「应用」才会写入；
- 可上传 GPG / SSH 公钥到 GitHub、比对已上传列表、删除公钥；
- Commit Graph / Diff 详情显示本地签名徽标（`%G?` / `verify-commit`）；GitHub 验证徽标只在 GitHub API 返回 `verified=true` 时显示 **Verified**，否则显示 Unverified 与原因诊断，绝不伪造。

### 4.10 配置多身份

Preferences → **Identities** 与 **Repository → Identity**：

- 创建 profile（`user.name` / `user.email` / 签名 / SSH key 路径等；不存私钥与 passphrase）；
- 解析优先级：仓库显式绑定 > 目录规则（glob）> remote URL 规则 > 默认 profile；
- 可检查 SSH key 存在性与权限（Unix 检查权限位，Windows 跳过并注明）；
- 「同步到 git config」是**显式开关，默认关闭**：开启后可预览 includeIf plan，再显式 apply，可 revert；Repository 页签可对当前仓库做显式绑定/解绑、查看 `git config --show-origin` 生效值、以及 repo-local 同步计划；
- 底部状态栏显示活动标签的生效身份与来源；新打开仓库命中规则时会自动套用并在顶部提示。

### 4.11 设置 / Preferences

Preferences 含 9 页：General、Git、Commit Signing、Identities、Accounts & Profiles、External Tools、Appearance、Repository、Advanced。设置分三层：内置默认 ← `<state-dir>/settings.json` ← `<repo>/.git/bosk-settings.json`（仅白名单键，Repository 页签提供「本仓库覆盖 / 跟随全局 / 恢复继承」）。

当前部分字段是**仅存储占位**（UI 说明中已标注）：自动 fetch 间隔与 Auto-Prune（等定时 fetch 接线）、初始提交数/懒加载（等 Commit Graph 消费）、Windows longpaths/autocrlf（git config 同步未自动写回）、外部编辑器/终端/Diff/Merge 工具与自定义命令（执行层未实现，自定义命令的快捷键字段也尚未注册）、主题切换与 Diff 字号/换行/行号/语法高亮/视图模式（等 Diff 视图消费）等。逐项列表见 [features.md](features.md)。

## 5. 平台验证状态与排障

### 5.1 验证状态

- **CI**：`ubuntu-latest` / `windows-latest` / `macos-latest` 三平台跑 clippy 与全量测试（外加 rustfmt、cargo-deny、R6 扫描）。最近一次 main 合并（PR #122）三平台 CI 全绿。
- **桌面 UI 真机**：项目实际开发与真机运行验证集中在 Windows；**Linux 与 macOS 的桌面 UI 真机未验证**（只有 CI 编译与测试）。Wayland/X11、IME、分数缩放的周度真机冒烟目前是 CI 中的占位 job + 人工清单，未自动化。

### 5.2 常见问题

| 现象 | 处理 |
| --- | --- |
| 启动后没有标签页 | 首次运行请把仓库路径作为位置参数传入；默认候选路径是开发者本机路径。 |
| `git` 相关报错 / 找不到 git | 确认系统 `git` 在 `PATH`（`git --version`）；Bosk 不内置 git。 |
| Status 面板不自动更新 | 仅活动标签启动 watcher；切回标签会刷新。可点「刷新」；仍失败查看错误条（如 `index.lock`）。 |
| 提交被拒绝 | Commit 面板会展示钩子输出并保留草稿；修正后重试，Bosk 不会加 `--no-verify`。 |
| 暂存/取消暂存报 `index.lock` | 说明有其它 git 进程持锁；Bosk 会退避重试，耗尽后提示稍后重试，不会自动删除别人的锁。 |
| GitHub PR 面板提示未连接 | 到 Preferences → Accounts & Profiles 连接；Device Flow 还需配置 OAuth App `client_id`。 |
| Device Flow 无法发起 | 未配置 `client_id`；到 Accounts & Profiles 填 OAuth App client_id，或设环境变量 `BOSK_GITHUB_CLIENT_ID`。 |
| 签名提交失败 | 检查 `gpg` / `ssh-keygen` 是否可用、key 是否过期、pinentry 是否弹出；Preferences → Commit Signing 可看分类提示与 plan 预览。 |
| 身份没有写入 git config | 「同步到 git config」默认关闭；在 Preferences → Identities 显式开启并预览/应用。 |
| 界面布局错乱 / 想恢复默认 | 关闭应用后删除 `<state-dir>/workbench-layout.json`，或用空的 `--state-dir` 启动。 |
| Windows 出现整文件 diff 噪声 | 检查 `core.autocrlf` 与文件行尾，开发/夹具建议 `core.autocrlf=false`。 |

## 6. 已知未实现 / 未验证（摘要）

- 未实现：命令面板（`Cmd/Ctrl+K`）、Vim 键位、内嵌终端、GitLab、AI 冲突合并与 AI 提交信息、外部编辑器打开、应用内打开文件夹/拖拽打开、安装包与自动更新、OS toast 通知、多窗口。
- 核心已实现但 Workbench UI 未接线：fetch/pull/push、分支管理、merge/rebase、stash/tag、reflog、行/hunk 暂存 UI、批量引擎与 Quick Sync UI、定时 fetch/更新、workspace 扫描、历史搜索、blame、文件历史、崩溃日志与 panic hook。
- 未验证：Linux / macOS 桌面 UI 真机（编译与测试由 CI 覆盖）；Wayland/X11/IME/缩放真机清单未自动化。

完整清单与逐项说明见 [features.md](features.md)。
