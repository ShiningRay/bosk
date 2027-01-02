# 贡献指南

面向参与 Bosk 开发的贡献者：环境、构建、测试、CI 门禁、代码规范、基准夹具与发布现状。用户上手见 [getting-started.md](getting-started.md)，架构见 [architecture.md](architecture.md)，上游规格见 [plan.md](plan.md)。

## 1. 开发环境

1. 安装 Rust：`rust-toolchain.toml` 固定 `channel = "stable"`，不要求 nightly；GPUI pre-1.0 不承诺 MSRV，跟随最新 stable。建议补充组件：

   ```sh
   rustup update stable
   rustup component add rustfmt clippy
   ```

2. 安装系统 `git`（写路径与大部分读路径都依赖它；建议较新版本，仓库验证环境为 git 2.55，CI 使用各平台 runner 自带 git）。
3. Linux 额外安装 GPUI 构建依赖（与 `.github/workflows/ci.yml` 一致）：

   ```sh
   sudo apt-get update
   sudo apt-get install -y --no-install-recommends \
     pkg-config libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
     libxcb1-dev libx11-dev libegl1-mesa-dev libgl1-mesa-dev \
     libfontconfig1-dev libfreetype-dev
   ```

4. Windows 使用 MSVC 工具链（`stable-x86_64-pc-windows-msvc`），需要 VS 2022 Build Tools 的链接器。仓库没有 `.gitattributes`，若 `core.autocrlf=true` 工作区会检出为 CRLF；开发/测试建议 `git config core.autocrlf false`，写 Rust 源文件保持 LF。
5. 可选：`cargo-deny` 用于本地复现许可证门禁（CI 固定 `0.22.3`）；`gh` CLI；`gpg` / `ssh-keygen`（签名测试与功能）。

```sh
cargo install cargo-deny --version 0.22.3
```

## 2. 分支与 PR 流程

- 从最新 `origin/main` 创建功能分支，命名沿用仓库既有风格：`phase0/...`、`phase1/...`、`phase2/...`、`phase3/...`、`phase4/...` 或 `fix/...`。
- **不直接推 main**；所有改动经 Pull Request 合并，PR base 为 `main`。
- 提交信息使用 conventional commits 风格，并尽量带 issue 编号：
  - `feat(scope): ... (#NN)`
  - `fix(scope): ...`
  - `test(scope): ...`
  - `docs(scope): ...`
  - `refactor(scope): ...` / `chore: ...`
- 一个 PR 聚焦一件事；不要顺手修改无关 crate。跨 crate 大改请说明依赖顺序与验证矩阵。
- 合并前必须通过 CI 全部门禁（见下节）；不要用关闭/跳过检查的方式合入。

## 3. CI 门禁

`.github/workflows/ci.yml` 在 PR、`push` 到 main、`workflow_dispatch` 与每周定时（`schedule`）触发：

| 检查 | 平台 | 本地复现命令 |
| --- | --- | --- |
| `rustfmt` | ubuntu-latest | `cargo fmt --all -- --check` |
| `cargo-deny` | ubuntu-latest | `cargo deny check`（CI 用 `cargo-deny@0.22.3`） |
| `R6 source-reference scan` | ubuntu-latest | `bash scripts/check-r6-source-refs.sh`（Windows 用 Git Bash） |
| `build-test` clippy | ubuntu / windows / macos | `cargo clippy --workspace --all-targets -- -D warnings` |
| `build-test` test | ubuntu / windows / macos | `cargo test --workspace` |
| `real-device-smoke` | ubuntu（仅 schedule） | 占位 job；X11/Wayland/IME/缩放的周度真机冒烟目前是人工清单（#21） |

CI 环境固定：`CARGO_INCREMENTAL=0`、`CARGO_PROFILE_DEV_DEBUG=0`、`CARGO_PROFILE_TEST_DEBUG=0`、`RUST_BACKTRACE=1`；`permissions: contents: read`；PR 并发组自动取消旧运行。

门禁要点：

- **许可证**（`deny.toml`）：只放行宽松许可（Apache-2.0、MIT、BSD-2/3、0BSD、BSL-1.0、ISC、Unicode-3.0、Zlib、CC0-1.0、MPL-2.0、`LicenseRef-MITNC-1.0`）；GPL/AGPL/LGPL 默认拒绝。`[sources]` 只允许 crates.io 与根 `Cargo.toml` 中显式记录的 `zed-industries/calloop`、`zed-industries/khronos-egl` 两个 fork。**不得顺手放宽白名单**；确需新增条目须在 PR 说明依赖与理由。
- **R6 源码边界**（`scripts/check-r6-source-refs.sh`）：禁止在 `Cargo.toml` / `Cargo.lock` / `crates/` / `tools/` 引入或复制 `zed-industries/zed`（Zed 编辑器本体，GPL-3.0）的源码与 crate；只允许依赖 Apache-2.0 的 `zed-industries/gpui` 与 `gpui-kit`（以及根 `[patch.crates-io]` 里的 calloop / khronos-egl fork）。`docs/` 允许在风险/许可证说明中引用 `docs/plan.md` 的边界描述。
- **三平台**：clippy 与全量测试必须 ubuntu / windows / macos 全绿；不要用 `#[cfg]` 跳过整块测试来凑绿，平台差异请写条件断言或明确说明。

## 4. 代码规范

### 4.1 通用

- 格式：`cargo fmt --all`；clippy：`cargo clippy --workspace --all-targets -- -D warnings`（CI 视为错误）。
- 错误处理：库 API 给出可分类错误类型（`Display + Error`），禁止空 catch / 吞错；后台线程失败经状态/错误快照传回主线程展示。
- 不新增未使用依赖；新增第三方依赖必须精确锁定版本（`=x.y.z`），并在根 `Cargo.toml` 或该 crate 的注释中说明理由与许可证；优先复用 workspace 已有依赖/同仓 path crate。
- 许多核心 crate 明确「零第三方依赖」或「零新增第三方依赖」（如 `task-scheduler`、`crash-reporting`、`signing`、`blame`、`file-history`、`history-search`、`conflict`、`git-write` 等）；改动前先读对应 crate 的 `Cargo.toml` 注释与 README。
- 禁止 `unsafe` 的 crate 保留 `#![forbid(unsafe_code)]`；不要为方便移除。
- 不提交生成物、`target/`、真实仓库夹具或密钥。

### 4.2 Git 与子进程安全

- **所有 git / gpg / ssh-keygen 子进程一律用 argv 数组**（`Command::args`），绝不拼接 shell 字符串；revision / 路径等以独立参数传入，必要时用 `--` 分隔。
- 写操作 100% 走系统 `git` CLI（不自己实现对象写入），以继承 hooks、GPG/SSH、LFS、credential helper。
- 默认环境：`GIT_TERMINAL_PROMPT=0`；提交/merge/rebase 等不挂起编辑器（`GIT_EDITOR=true` / `-c core.editor=true`）；**绝不自动附加 `--no-verify`**。
- 不自动 `--force` / `--force-with-lease`（只有显式请求才生成）；不删除（无 prune/clean/reset/rm/stash drop 等默认行为）；不自动清理他人的 `index.lock`。
- 取消/超时必须终止**整棵子进程树**（Unix 进程组 / Windows `taskkill /T /F` 或 Job Object；见 `task-scheduler::subprocess`、`crates/git-engine/src/proc.rs`）。
- 凭据/token：明文绝不进日志、错误、`Debug`/`Display`、settings JSON 或崩溃报告；GitHub token 只走 OS keychain；敏感键写入 JSON 层直接拒绝。所有来自 git/HTTP 的文本在展示/记录前按需 `redact_url_credentials` / `crash_reporting::redact`。
- 破坏性/对外写操作（PR 评论、合并、关闭、删除分支、签名配置写入、身份同步、暂存等）必须由用户显式点击确认；先展示 plan 或影响说明，不静默执行。

### 4.3 UI / 异步纪律

- **主线程零 IO**：所有 git 子进程、网络、文件遍历、keychain、日志写入放后台线程/`Scheduler`；主线程通过快照 revision 轮询 + 限频 `cx.notify()` 更新 UI。
- **超过 100 行的列表必须虚拟化**：使用 `ui-workbench::virtual_list`（GPUI Kit 虚拟 `List` / `Tree`）；禁止把大集合直接铺进 `div().children(...)`（`docs/plan.md` §8 R3，Code Review 门禁）。
- 后台任务句柄 drop 即取消；切换选中项/标签/关闭窗口时旧结果不得覆盖新状态（`LatestSlot`/generation 令牌）。
- 新增快捷键必须同时更新 `docs/shortcuts.md` 与 `ui-workbench` 派发测试；不要只写文档不接线。
- 不修改 `docs/plan.md` 正文来追认实现；实现差异写进 `docs/features.md` / `docs/architecture.md` 或 crate README。

### 4.4 测试要求

```sh
cargo test -p <crate>
cargo test --workspace
cargo clippy -p <crate> --all-targets -- -D warnings
```

- **真实 git，不 mock 核心行为**：git 相关测试用 `git init` / `git worktree` / bare remote / 临时目录构造真实场景；仅网络客户端/UI API 边界允许 fake trait（如 `PrApi`、`MyWorkApi`、`GitHubPrApi` 测试注入）。
- 临时仓库与测试设置隔离：设置 `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_NOSYSTEM` 指向临时路径；夹具内固定 `core.autocrlf=false` 与测试用 `user.name` / `user.email`；不要在测试中读写用户真实 `~/.gitconfig`、真实仓库或真实 GitHub。
- 关键边界要覆盖：CRLF、无尾换行、空文件、rename/删除/模式变化、二进制拒绝、部分行重叠、submodule/gitlink、索引锁冲突、权限失败、取消与超时、并发竞态、截断、非 UTF-8/中文路径、错误分类。
- 暂存引擎黄金测试库（648 例，`crates/diff-core/tests/staging_golden_500.rs`，自定义 harness）：

  ```sh
  cargo test -p diff-core --test staging_golden_500 -- --list
  cargo test -p diff-core --test staging_golden_500 -- --case "<case-id>"
  ```

  失败会把场景快照与复现命令落盘到 `target/staging-golden-failures/<case-id>/`。不要删除失败测试或降低断言来凑绿。
- UI 集成测试使用 `gpui-kit` 的 `TestAppContext` / `VisualTestContext`（`#[gpui_kit::test]`），仓库 `ui-workbench/tests/` 已有 16 个测试文件覆盖 Commit Graph、Diff、Status、暂存、提交、冲突、Sidebar、布局恢复、Preferences 快捷键、PR、通知/My Work、签名、身份等。
- 提交前至少跑你改动 crate 的 test + clippy + `cargo fmt --all -- --check`；跨 crate/公共 API 改动跑全 workspace。

## 5. 基准夹具（bench-fixtures）

### 5.1 生成夹具

`tools/bench-gen` 是独立 workspace（不进根 workspace），只调用 git CLI，零第三方依赖，同 `--seed` 完全可复现。

```sh
cd tools/bench-gen
cargo build --release

# 百万提交仓库（默认参数示例；目标目录建议在仓库外）
target/release/bench-gen gen-repo --commits 1000000 \
  --out /path/outside/repo-1m --branches 8 --checkpoint-every 50000

# 5 万文件脏工作区
target/release/bench-gen gen-dirty --files 50000 --out /path/outside/dirty-50k
```

- Windows 产物为 `target/release/bench-gen.exe`；全量生成 1M commits 约 10–15 分钟、pack 约 2.9 GB，dirty-50k 约 2–5 分钟。
- 小规模冒烟：`gen-repo --commits 10000 --branches 4 --checkpoint-every 5000`；`gen-dirty --files 2000`。
- 校验：`git -C <repo-1m> rev-list --count HEAD` == 1,000,000；`git -C <repo-1m> status --porcelain` 为空；`dirty-50k` 的 `status --porcelain` 行数 ≈ 15% × N。详见 [tools/bench-gen/README.md](../tools/bench-gen/README.md)。

### 5.2 运行基准

注意：源码中部分 bench 默认路径写死为开发者 Windows 路径（如 `C:\Users\ShiningRay\bench-fixtures\repo-1m`）。**在其他机器上请显式传 `--repo` / 路径参数**。

```sh
# Workbench：Commit Graph 首屏/滚动/跳转（默认 100k 窗口，可 --count N；报告后 2.5s 自动关窗）
cargo run --release -p ui-workbench -- --bench --repo /path/outside/repo-1m --count 100000

# Workbench：Diff 管道（自建临时夹具，覆盖 ≤2k 行普通 commit 与 50k 行大 commit）
cargo run --release -p ui-workbench -- --diff-bench

# Workbench：Sidebar 5,000 refs 虚拟 Tree（自建临时夹具）
cargo run --release -p ui-workbench -- --sidebar-bench

# Workbench：Status 50k 脏工作区（默认 dirty-50k 开发机路径，请显式 --repo）
cargo run --release -p ui-workbench -- --status-bench --repo /path/outside/dirty-50k

# Workbench：真实 rebase 冲突演示（临时仓库，只读展示，不修改真实仓库；窗口保持 60s）
cargo run -p ui-workbench -- --conflict-demo
```

- `ui-workbench` 的 bench 模式使用临时 state-dir 且强制默认布局，不读/不污染真实布局；`BENCH` / `DIFFBENCH` / `SIDEBARBENCH` / `STATUSBENCH` 行打印到 stdout；RSS 在进程外采样（例如 PowerShell `Get-Process -Id <pid> | Select WorkingSet64`）。

```sh
# ui-diff：2k/50k 行合成 patch 或真实 patch；--auto-bench 自动切换 Split/Unified 与帧测量
cargo run --release -p ui-diff -- --sample 50000 --auto-bench --quit-after-ms 20000
cargo run --release -p ui-diff -- --repo /path/to/repo --mode split

# ui-graph：流式 Commit Graph 切片；--verify 与系统 git CLI 对照
cargo run --release -p ui-graph -- /path/outside/repo-1m --count 100000 --bench --verify
```

```sh
# git-engine 核心基准 examples
cargo run --release -p git-engine --example stream_bench -- /path/outside/repo-1m --count 100000
cargo run --release -p git-engine --example cat_file_bench -- --repo /path/outside/repo-1m --count 759
cargo run --release -p git-engine --example status_bench -- --repo /path/outside/dirty-50k --impl both --iters 5 --compare

# workspace-scan 10 万目录基准（默认 #[ignore]）
cargo test -p workspace-scan --release bench_100k -- --ignored --nocapture
```

- 这些基准当前**不接入 CI 自动断言**；历史实测数据记录在各 crate README / PR 报告中。性能相关改动请附上至少一次可复现的 bench 前后对比。

## 6. 发布（现状）

当前仓库**没有发布流水线**，也没有安装包、代码签名、公证或自动更新实现。已知事实：

- 根 workspace 版本 `0.1.0`，`publish = false`；License 为 `LicenseRef-MITNC-1.0`（非 OSI，分发渠道可能受限，见 `LICENSE`）。
- 可构建的二进制：`ui-workbench`（主入口）、`ui-diff`、`ui-graph`、`bosk-app`（冒烟壳）；均无版本资源/图标/安装器配置。
- 用户侧 `git clone && cargo run -p ui-workbench -- <repo>` 即可运行。

未来发布前需要补齐（规划项，尚未实现）：Windows/macOS/Linux 打包（deb/AppImage/Flatpak/安装包）、macOS 公证、Windows 代码签名、自动更新与灰度、崩溃报告上传后端、发布 CI。若 PR 涉及分发/版本/`Cargo.toml` 版本或 `deny.toml` 源码白名单，请在 PR 单独说明并谨慎评审。

## 7. 文档贡献

- 文档只改 `README.md` 与 `docs/**`；不修改 `docs/plan.md` 正文（它是上游规格/历史决策记录），新增现状文档优先放 `docs/features.md`、`docs/architecture.md` 等。
- 所有相对链接必须在 GitHub 上可解析；引用代码时给出真实路径与行号，不编造未实现功能。
- 功能状态要区分「已接入 UI / 核心已实现但 UI 未接线 / 未实现 / 未验证」；OS toast、Linux/macOS UI 真机等未做项必须标注。
- 快捷键文档（[shortcuts.md](shortcuts.md)）必须与 `crates/ui-workbench/src/workbench.rs` 的实际 `KeyBinding::new` 保持一致；新增或修改快捷键的同一 PR 需更新该文档。
- 提交前检查：`git diff --check`（空白错误）、markdown 链接路径存在性、文档与代码/CI 现状是否一致。
