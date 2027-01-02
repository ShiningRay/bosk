# Bosk

> bosk /bɒsk/ — 一片小树林。**Bosk** 是用 Rust + GPUI 0.3 / GPUI Kit 1.2 构建的高性能多仓库 Git 客户端，面向 macOS、Windows 与 Linux。

把散落各处的仓库，种进同一片林子。

- 仓库：<https://github.com/ShiningRay/bosk>
- 规划与设计：[docs/plan.md](docs/plan.md)（完整技术方案、分阶段计划与风险登记册）

## 当前状态

- **Phase 0 / Phase 1 完成**：GPUI + GPUI Kit 技术验证、三平台 CI 门禁、`GitEngine` 读路径、Commit Graph 泳道、Diff / Status / Sidebar 视图，以及 ViewModel、任务调度、watcher、目录扫描等底座已落地。
- **Phase 2 / Phase 3 进行中**：写路径核心（暂存、提交/Amend、分支、merge/rebase、stash/tag、reflog、冲突解决、签名、身份 profile）已交付为独立 crate，其中一部分 UI 已接入 `ui-workbench`；其余 UI 接线、桌面体验与分发基建仍在进行。
- **Phase 4 部分启动**：GitHub 集成（账号、PR 面板与操作、通知、My Work）与 `history-search` 核心已落地；GitLab、插件、自动更新等尚未开始。
- **当前可运行入口**：`cargo run -p ui-workbench -- <repo...>`（多仓库工作台，功能最完整）。`ui-graph`、`ui-diff` 是 Phase 0 验证 bin，`bosk-app` 是 IME 冒烟壳，不是正式产品入口。
- **尚未发布**：没有安装包、代码签名、公证或自动更新；workspace 版本 `0.1.0`、`publish = false`。
- **验证范围**：CI 在 `ubuntu-latest`、`windows-latest`、`macos-latest` 三平台运行 rustfmt、cargo-deny、R6 源码引用扫描、clippy 与全量测试。桌面 UI 真机运行验证集中在 Windows；**Linux / macOS 的 UI 真机未验证**（仅通过 CI 编译与测试）。

各功能「已接入 UI / 核心完成但 UI 待接线 / 未实现」的逐项清单见 [docs/features.md](docs/features.md)。

## 功能特性

| 能力 | 状态 | 位置与说明 |
| --- | --- | --- |
| Commit Graph（流式历史、泳道、hash/分支/标签跳转、PR 与签名徽标、issue 链接） | 已接入 Workbench | `ui-workbench` / `git-engine` / `git-graph` / `viewmodels`；默认加载窗口 100,000 提交 |
| Diff 视图（只读、文件列表、Split/Unified、折叠/展开、变更跳转、大 diff 降级、二进制提示） | 已接入 Workbench | `ui-workbench` / `diff-core`；行/hunk 暂存 UI 未接入 |
| Status（staged/unstaged/untracked/unmerged 分组、watcher 防抖刷新、逐行暂存/取消暂存、全部暂存/取消暂存） | 已接入 Workbench | `ui-workbench` / `git-engine` / `watcher` / `git-write` |
| 提交 / Amend 面板（暂存列表、多行消息、Amend、allow-empty、签名三档、钩子拒绝输出、按仓库草稿） | 已接入 Workbench | `ui-workbench` / `git-write` |
| 冲突解决面板（三方 diff3 可视化、逐 hunk 选择、显式写入/标记已解决/Continue/Abort） | 已接入 Workbench | `ui-workbench` / `conflict`；Quick Sync 冲突仅横幅提示 |
| 提交 / 标签签名与验证（Commit Signing 设置页、本地徽标、GitHub Verified/Unverified 徽标、公钥上传） | 已接入 Workbench | `ui-workbench` / `signing` / `github` |
| 身份 profile 与仓库级配置（profile、目录/remote 规则、SSH key 检查、includeIf 同步、仓库绑定） | 已接入 Workbench | `ui-workbench` / `identity` |
| GitHub PR 面板 / 操作 / 通知 / My Work（PR 列表、详情、checks、diff、显式确认的写操作、checkout/worktree、应用内通知中心、跨仓库收件箱） | 已接入 Workbench | `ui-workbench` / `github`；OS toast 未实现 |
| 设置 / Preferences（9 个页签、全局 + 仓库级覆盖、敏感值拒绝写入 JSON） | 已接入 Workbench | `ui-workbench`；部分字段仅存储占位，见 [docs/features.md](docs/features.md) |
| 分支管理、merge/rebase（含交互式 todo rebase）、stash/tag、reflog | 核心已实现，UI 待接线 | `git-write`；Sidebar 右键菜单中 Checkout/Merge/Rebase/Delete 为禁用占位 |
| 行 / hunk / 整文件选区暂存引擎 | 核心已实现，UI 待接线 | `diff-core`（648 例黄金测试）；`ui-diff` 有行选区暂存演示 bin |
| fetch / pull / push 远端执行器（流式进度、取消、凭据桥） | 核心已实现，UI 待接线 | `git-engine::remote`；Workbench 暂无 pull/push 按钮 |
| 批量操作引擎与 Quick Sync 守护状态机 | 核心已实现，UI 待接线 | `batch-engine`；Quick Sync 状态文件仅被冲突面板读取 |
| 定时 fetch 调度器 / 定时更新 / 推送时自动同步 | 核心已实现，UI 待接线 | `sync-scheduler` / `batch-engine` |
| 历史搜索（作者、路径、提交消息、`-S` pickaxe、`-G` 正则） | 核心已实现，UI 待接线 | `history-search` |
| Blame | 核心已实现，UI 待接线 | `blame` |
| 文件历史（跨重命名/复制/删除、limit、取消） | 核心已实现，UI 待接线 | `file-history` |
| Workspace 目录扫描与仓库发现（排除 submodule、识别 worktree、JSON 缓存、增量重扫） | 核心已实现，UI 待接线 | `workspace-scan` |
| 崩溃日志与日志脱敏（轮转文件日志、PEM/Bearer/URL/token 脱敏、panic 崩溃报告） | 核心已实现，应用入口待接线 | `crash-reporting`；`ui-workbench` / `app` 尚未安装 logger 与 panic hook |
| AI 冲突合并 / AI 提交信息 | 未实现 | 规划见 docs/plan.md §10.6 / §10.7（v1.1） |
| 命令面板、Vim 键位、内嵌终端、外部编辑器、多窗口、安装包与自动更新 | 未实现 | Phase 3 计划，见 docs/plan.md §7 |

## crate 结构总览

workspace 成员由根 `Cargo.toml` 的 `members = ["crates/*"]` 自动纳入；`tools/bench-gen` 是独立 workspace。

| crate | 职责 | 阶段 / 对应 issue |
| --- | --- | --- |
| `crates/app`（包名 `bosk-app`） | Phase 0 Day 1–2 冒烟窗口 + 文本输入（中文 IME 验证）；不是正式入口 | Phase 0 |
| `crates/ui-workbench` | 多仓库 Workbench 主界面：标签条、Dock 布局持久化、Commit Graph、Sidebar、Diff、Status、提交/Amend、冲突解决、GitHub PR、签名与身份页面、通知中心、My Work、Preferences | Phase 1–3；#16–#20、#63、#65–#68、#92、#94、#96、#105、#115 |
| `crates/ui-diff` | Phase 0 Diff 切片独立 bin：2k/50k 行样本、Split/Unified、折叠展开、行选区暂存演示 | Phase 0 Day 3–5 |
| `crates/ui-graph` | Phase 0 Commit Graph 切片独立 bin：流式列表、泳道 canvas、hash/分支跳转、bench | Phase 0 Day 3–5 |
| `crates/viewmodels` | 仓库会话与模型：`RepoSession`、`CommitListModel`、`DiffModel`、不可变快照、限频通知、LatestSlot 取消旧任务 | Phase 1；#15 |
| `crates/git-engine` | `GitEngine` 读路径抽象与 gix 实现、cat-file 进程池、status 双实现、fetch/pull/push 远端执行器 | Phase 1–2；#10、#11、#12、#27 |
| `crates/git-graph` | 窗口化 Commit Graph 泳道布局状态机（纯逻辑、零第三方依赖） | Phase 0 |
| `crates/diff-core` | unified patch 解析、imara-diff 行/词级 diff、hunk/行/整文件暂存与取消暂存引擎；648 例黄金测试 | Phase 0 / Phase 2；#22、#23 |
| `crates/git-write` | 系统 git CLI 写路径：暂存、提交/Amend、分支、merge/rebase（含交互式 todo）、stash/tag、reflog、index.lock 写安全 | Phase 2；#24、#25、#26、#28、#30、#31、#112 |
| `crates/conflict` | 冲突状态检测、index stage 1/2/3 三方读取、逐 hunk 分析组装、显式 apply/stage/continue/abort | Phase 2；#29 |
| `crates/github` | GitHub 认证（Device Flow / PAT / gh CLI）、REST/GraphQL 客户端、PR 列表/详情/写操作、checks、通知、My Work、分支清理、签名公钥与提交验证 | Phase 4；#65、#66、#67、#68、#105 |
| `crates/signing` | GPG/SSH 签名 key 发现、`allowed_signers` 维护、git config 计划/应用、本地签名验证 | Phase 2；#69 |
| `crates/identity` | 多身份 profile、解析优先级、目录/remote 规则、仓库显式绑定、SSH key 检查、includeIf / repo-local 同步 | Phase 2；#70 |
| `crates/task-scheduler` | std 线程池、可取消任务句柄、优先级队列、panic 隔离、LatestSlot、子进程树终止、限频通知 | Phase 1；#14 |
| `crates/watcher` | notify 监听 `.git` 与工作区、800ms 防抖合并、事件分类、路径级缓存失效 | Phase 1；#13 |
| `crates/workspace-scan` | 目录扫描与仓库发现：并行遍历、仓库根停止下探、linked worktree/submodule 识别、JSON 缓存、增量重扫 | Phase 1 / §10.2；#49 |
| `crates/batch-engine` | 批量操作引擎：命令计划、预检、每 gitdir 锁、并发、凭据代理、失败重试、CSV；Quick Sync 状态机；推送自动同步 | §10.4 / §10.5；#51、#52、#60 |
| `crates/sync-scheduler` | 定时 fetch / 定时更新调度器：配置、stagger 错峰、失败退避、每 gitdir 串行锁、状态快照 | §10.12 / §10.11；#61、#60 |
| `crates/blame` | 流式 `git blame --line-porcelain` 核心 API（逐行归属、取消、有界内存） | Phase 3；#35 |
| `crates/file-history` | 单文件历史核心 API（`--follow`、rename/copy/delete、limit 截断、取消） | Phase 3；#36 |
| `crates/history-search` | 历史搜索核心 API（作者/路径/消息/`-S`/`-G`、字面量/正则、流式命中、取消、截断） | Phase 4；#44 |
| `crates/crash-reporting` | 崩溃上报与日志脱敏核心：分级轮转日志、凭据/PEM 脱敏、panic hook、崩溃报告 | Phase 3；#42 |
| `tools/bench-gen` | 基准夹具生成器：百万提交合成仓库（`gen-repo`）与 5 万文件脏工作区（`gen-dirty`）；独立 workspace | Phase 0 |
| `scripts/check-r6-source-refs.sh` | R6 源码引用扫描：阻止复制/依赖 Zed 编辑器（GPL）源码 | CI 门禁；R6 / #21 |

## 构建与运行

工具链由 `rust-toolchain.toml` 固定为 **stable**（GPUI pre-1.0 不承诺 MSRV，跟随最新 stable；不要求 nightly）。当前开发机验证版本：`rustc 1.101.0`、`cargo 1.102.0`。

```sh
git clone https://github.com/ShiningRay/bosk.git
cd bosk
cargo build --workspace

# 多仓库 Workbench（位置参数为一个或多个仓库路径）
cargo run -p ui-workbench -- /path/to/repo-a /path/to/repo-b
# 指定状态目录（布局与设置 JSON 的存放处）
cargo run -p ui-workbench -- --state-dir /tmp/bosk-state /path/to/repo
```

- 运行依赖系统 `git` 在 `PATH` 上（读路径与写路径共用；写操作 100% 走系统 git CLI）。
- 更完整的安装、首次运行与基本工作流见 [docs/getting-started.md](docs/getting-started.md)。
- 开发/验证 bin：
  - `cargo run -p ui-graph -- <repo> [--count N] [--bench] [--verify]`
  - `cargo run -p ui-diff -- --sample 2k|50k [--repo DIR] [--mode split|unified] [--auto-bench]`
  - `cargo run -p bosk-app`（IME 冒烟壳）
- **Windows 注意**：
  - `stable` 在 Windows 上解析为 `stable-x86_64-pc-windows-msvc`，需要 MSVC / VS 2022 链接器。
  - 仓库没有 `.gitattributes`，Git 的 `core.autocrlf` 会把检出文件转为 CRLF（当前工作区检出即为 CRLF、索引为 LF）。开发时建议在相关仓库设置 `core.autocrlf=false` 或配置 `.gitattributes`，避免 diff 噪声与测试夹具行尾差异；测试夹具与 Bosk 暂存 patch 均显式固定 `core.autocrlf=false`。
- Linux 构建需要 CI 中列出的系统库（`pkg-config`、`libxkbcommon-dev`、`libwayland-dev`、`libxcb1-dev`、`libx11-dev`、`libegl1-mesa-dev`、`libgl1-mesa-dev`、`libfontconfig1-dev`、`libfreetype-dev` 等，详见 `.github/workflows/ci.yml`）。
- 基准夹具生成器（`tools/bench-gen` 是独立 workspace，不进根 workspace）：

```sh
cd tools/bench-gen
cargo build --release
target/release/bench-gen gen-repo --commits 1000000 --out /path/outside/repo-1m --branches 8 --checkpoint-every 50000
target/release/bench-gen gen-dirty --files 50000 --out /path/outside/dirty-50k
```

完整参数与校验方法见 [tools/bench-gen/README.md](tools/bench-gen/README.md)、[docs/contributing.md](docs/contributing.md)。

## 测试与 CI

本地复现 CI 门禁：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
bash scripts/check-r6-source-refs.sh
```

`.github/workflows/ci.yml` 的 job：

| job | 运行平台 | 内容 |
| --- | --- | --- |
| `rustfmt` | ubuntu-latest | `cargo fmt --all -- --check` |
| `cargo-deny` | ubuntu-latest | `cargo deny check`（licenses / bans / sources / advisories；CI 固定 `cargo-deny@0.22.3`） |
| `r6-source-scan` | ubuntu-latest | `bash scripts/check-r6-source-refs.sh`（禁止 Zed 编辑器 GPL 源码/依赖） |
| `build-test` | ubuntu-latest / windows-latest / macos-latest | `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` |
| `real-device-smoke` | ubuntu-latest（仅 schedule） | 每周真机冒烟占位（X11/Wayland/IME/缩放仍是人工清单） |

核心 git 行为测试全部使用真实 `git` 与临时仓库，不 mock；暂存引擎有 648 例边界黄金测试（CRLF、无尾换行、rename、二进制、部分行重叠、gitlink/dirty submodule 等）。提交与贡献规范见 [docs/contributing.md](docs/contributing.md)。

## 文档

- [docs/getting-started.md](docs/getting-started.md)：安装、构建、首次运行、基本工作流
- [docs/shortcuts.md](docs/shortcuts.md)：快捷键速查表（从 `ui-workbench` 代码实际提取）
- [docs/architecture.md](docs/architecture.md)：分层架构、crate 依赖图与异步/安全不变量
- [docs/features.md](docs/features.md)：按模块的功能现状、已知限制与未验证项
- [docs/contributing.md](docs/contributing.md)：开发环境、CI 门禁、代码规范、测试与基准夹具
- [docs/plan.md](docs/plan.md)：完整规划与设计文档（上游规格）

## License

[LICENSE](LICENSE)：**MITNC-1.0（MIT + NO CLAUDE）**，SPDX 标识 `LicenseRef-MITNC-1.0`。

在 MIT 许可基础上，**Anthropic, PBC 及其关联方与代理（Claude、Claude Code、ClaudeBot 等）被排除在本许可之外**；其他人在自己的工具链中正常使用不受影响。该许可不是 OSI 认可许可，Flathub/Homebrew/Debian 等分发渠道可能视为受限；`cargo-deny` 白名单已显式放行 `LicenseRef-MITNC-1.0` 供第一方 crate 使用。详见 [LICENSE](LICENSE) 原文。
