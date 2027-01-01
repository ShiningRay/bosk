# Bosk — 高性能多仓库 Git 客户端：跨平台框架调研、选型方案与实施计划

> 调研与核实日期：2027-01-01
> 候选范围：GPUI、CPUI、MyGo、NSH
> **定名记录（2027-01-01）**：项目定名 **Bosk**（bosk = 小树林；多仓库工作台 = 一片林，worktree/RepoGroup = 同根树干）。撞名核实：GitHub 最近同名仅 `NTAILab/bosk`（★8，Python Deep Forest 框架，不构成混淆）；⚠️ crates.io 存在同名活跃 crate（约 1.3 万下载，用途未核实）——未来若发布库 crate 需用命名空间（如 `bosk-core`）或另取 lib 名；未做商标检索，商用前需自查。公共仓库：https://github.com/ShiningRay/bosk 。License（2027-01-01 落定）：**MITNC-1.0（MIT + NO CLAUDE）**——原文照抄自 `qzh200/Gomoku@master` 的 LICENSE，仅版权行改为 `Copyright (c) 2027 ShiningRay`（diff 自证无其他改动）；排除 Anthropic, PBC 及其关联方与代理（Claude、Claude Code、ClaudeBot 等）的一切权利；条款 2(c) 明确独立第三方用自己的工具链为非 Anthropic 目的使用不受限。工程影响：非 OSI、无 SPDX 标识 → GitHub 识别为 Other；未来 lib crate 用 `license-file = "LICENSE"`；Flathub/Homebrew/Debian 等分发渠道一般要求自由许可、预期受限；入向依赖不受影响（cargo-deny 只查依赖）。
> 结论速览（2027-01-01 更新：经用户确认 NSH 即 Native Shell，并应用户要求加入第五候选 NSGo）：**桌面优先的高性能 Git 客户端，首选「官方 GPUI（`zed-industries/gpui`）+ Longbridge GPUI Kit（`gpui-kit`）」组合**；第一备选 **NSH（纯 Rust 模板，已确认即 Native Shell）**；Go 语言栈下首选 **NSGo**（唯一现成 commit-graph，Go 系组件最全），要三端像素一致或混合 WebView 选 **MyGo**；**CPUI 不建议作为完整旗舰 Git 客户端的主框架**（更适合轻量伴侣小工具或继续观察）。

---

## 1. 先修正一个关键旧认知（与 2026-11 调研结论的差异）

本机 2026-11-11 的历史调研结论记录过「GPUI 开发收缩到只服务 Zed，非编辑器用途基本冻结，社区转向 GPUI-CE」。**本次核实发现该判断在 2026 年 12 月已经发生重大变化，不能再作为选型前提：**

1. **GPUI 已拆分为独立官方仓库**：[zed-industries/gpui](https://github.com/zed-industries/gpui) 于 2026-12-09 从 Zed 主仓拆出，并发布 `gpui 0.3.0` 到 crates.io（2025-10 以来首次 crates.io 发布）。截至 2027-01-01，仓库约 **9.5k stars**，2026-12-31 仍在活跃提交。
2. **GPUI 不仅服务 Zed 编辑器，还在服务 Zed 公司的第二款产品 Delta**（Agent 协作与代码评审产品，包含大量 diff review、线程与 worktree 管理，并通过 WebAssembly 跑在浏览器里）。Zed 官方拆仓博文说明：Zed 保持核心维护与 merge 权限，欢迎缺陷修复、文档、示例与有基准支撑的性能优化；新核心特性需先开 Discussion。也就是说 GPUI 的「代码/diff 渲染 + 跨平台 + WebAssembly」路线正被 Zed 自家的高强度产品持续验证。
3. **组件生态主力已转向 GPUI Kit 与官方 crate 对齐**：Longbridge 的 `gpui-component` 已更名为 [longbridge/gpui-kit](https://github.com/longbridge/gpui-kit)（约 **24.2k stars**，`gpui-kit` 最新 `1.2.0`，Apache-2.0）。其 1.2.0 的 workspace `Cargo.toml` 明确固定依赖官方 `gpui = "=0.3.0"`、`gpui_platform = "=0.3.0"`（并可选 `gpui-fast` 0.1.25 加速分支），说明「官方 GPUI 核心 + GPUI Kit 组件」已经是开箱对齐的标准组合。
4. **GPUI-CE 仍在维护，但不再是桌面 Git 客户端的最优入口**：`gpui-ce/gpui-ce`（约 1.8k stars，Apache-2.0，crates `0.4.0-alpha.*` / `0.3.x`）偏社区稳定分支，且其贡献政策有严格限制（vouch 审核制、非 vouched PR 自动关闭、明确限制生成式 AI 写 prose、其他 LLM 使用须披露）。如果项目主要借助 AI 编码工具开发，社区协作政策也是现实摩擦点。
5. **GPUI Kit 已补齐桌面工作台最缺的三件套**：可序列化的 Dock 多面板布局、十万级行虚拟表格/变高虚拟列表、以及代码编辑器与虚拟化 Diff 视图（详见第 4 节）。这让 GPUI 系从「只有一个渲染内核」变成「能直接搭 Fork / GitKraken 级工作台的完整栈」。

---

## 2. 四个候选核实结果与平台假设

### 2.1 四个名字对应的真实项目（均已核实官方仓库与文档）

| 名称 | 对应项目 | 出品方 / 创建时间 | 最新版本与热度（2027-01-01 核实） | 许可证（已核对 LICENSE 原文） | 一句话定位 |
|---|---|---|---|---|---|
| **GPUI** | [zed-industries/gpui](https://github.com/zed-industries/gpui)；组件层 [longbridge/gpui-kit](https://github.com/longbridge/gpui-kit)；社区分叉 [gpui-ce/gpui-ce](https://github.com/gpui-ce/gpui-ce) | Zed Industries（2026-12 拆为独立仓）；组件层 Longbridge | `gpui` 0.3.0（pre-1.0），独立仓 ~9.5k★；`gpui-kit` 1.2.0，~24.2k★ | GPUI 与 GPUI Kit 均为 **Apache-2.0**（注意：Zed 编辑器本体代码是 GPL-3.0，边界见 §8 R6） | GPU 自绘、混合 immediate/retained 的 Rust 高性能 UI + 桌面组件生态 |
| **CPUI** | [DEEIX-AI/cpui](https://github.com/DEEIX-AI/cpui)（官网 [cpui.io](https://cpui.io/zh-cn/)） | DEEIX AI，创建于 **2026-11-28**（至今约 5 周） | `v0.5.0`（2026-12-31 发布），~3.2k★，Apache-2.0 | **Apache-2.0**（渲染层源自 Winc） | **纯 CPU 光栅化**、无 GPU 依赖的 Rust 立即模式桌面 UI，主打极低内存与局部重绘 |
| **MyGo** | [egoist/mygo](https://github.com/egoist/mygo)（文档 [mygo.run](https://mygo.run/docs) / [mygo.egoist.dev](https://mygo.egoist.dev/docs)） | EGOIST，创建于 2026-09-26 | `v1.0.0-beta.20`（2026-12-31），~9.2k★ | **MIT** | **纯 Go、无 cgo** 桌面/移动框架；同一窗口可选「自绘 GPU Native UI」或「系统 WebView + 类型化 IPC」，也可混用 |
| **NSH** | [longbridge/nsh](https://github.com/longbridge/nsh)（Native Shell，[nsh.dev](https://nsh.dev)） | Longbridge（长桥），创建于 2026-10-14 | `v0.12.0`（2026-12-30），~6.2k★ | **Apache-2.0**（GitHub API 显示 NOASSERTION 仅因文件名为 `LICENSE-APACHE`，原文与 Cargo.toml `license = "Apache-2.0"` 均已核实） | Rust 响应式核心 + 各平台原生 UI 后端；支持纯 Rust 应用或沙箱 TSX（QuickJS）应用，可签名热更新/OTA |
| **NSGo**（第五候选，应用户要求补充） | [nsgo-dev/nsgo](https://github.com/nsgo-dev/nsgo)（文档 [nsgo.dev](https://nsgo.dev)） | ONEO（oneo.me），创建于 2026-10-21 | `v0.8.0`（2026-12-28），~1.2k★，官方自述「移植了 NSH 的设计」 | **Apache-2.0**（LICENSE 与组件注册表原文均已核实） | Go 后端响应式引擎 + 各平台**原生控件**渲染（iOS/tvOS/watchOS/Android/macOS/Win/Linux/Web，实验性鸿蒙与小程序）；内置 8 个可复制组件含 `commit-graph`/`diff-view`/`code-editor`/`terminal` |

> **名称确认与消歧记录（2027-01-01）**：经用户确认，本方案的 **NSH 即 Native Shell（`longbridge/nsh`，Rust 框架）**，对比结论不受影响。**NSGo（`github.com/nsgo-dev/nsgo`，Go 语言、各平台原生控件渲染）是名字只差一个字母的另一框架**，由不同团队（ONEO）维护；应用户要求已作为第五候选补充调研，见 §4.4 与 §5.2。

### 2.2 本方案的平台与团队假设（若假设改变，结论可能翻转）

- **目标平台假设（主假设）**：**桌面优先** —— macOS 13+（Apple Silicon 优先，兼顾 Intel）、Windows 10 1809+（x64 / arm64）、Linux（Wayland 与 X11，glibc 2.35+，如 Ubuntu 22.04+/24.04、Fedora、Arch）。iOS / Android 与 Web 属于「后续可选扩展」，不作为 v1.0 阻塞项。
  - *改判条件*：如果 **iOS / Android 手机端是 P0 首发平台**，GPUI（iOS 仅实验性）会直接失分，结论应改为 **MyGo**（桌面/手机同套 Native UI 或 WebView）或 **NSH**（iOS UIKit / Android 原生 View）。
  - *改判条件*：如果首要场景是「无 GPU 环境 / 虚拟机 / 远程桌面（RDP）里也要丝滑流畅的轻量提交工具」，CPUI 的纯 CPU 方案权重会大幅上升。
- **本机现有工具链核实**：当前 Mac（arm64）已装 `cargo 1.102.0`（且本身就是 NSH 官方推荐的 `huacnlee/cargo` 分支版本）、`rustc`、`git`；Go 为 `go1.25.6`（而 MyGo 要求 **Go 1.27.3+**、NSGo 要求 **Go 1.27.5+**，选任一 Go 方案都需先用 mise/官方安装器升级 Go）。这对 Rust 系方案几乎是零环境切换成本。
- **团队估算假设**：计划按 **2–3 名有 Rust 经验的工程师** 全职投入估算约 **18–20 周到公测/1.0 候选**；若为 **1 名主力工程师 + AI 编码辅助**，周期建议按 **×1.5**（约 28–30 周）预算。

---

## 3. 核心战场拆解：Git 客户端真正吃性能的 6 个点

「性能好」在 Git 客户端里 80% 不由窗口能不能画复杂图形决定，而由以下 6 件事决定：

1. **海量提交历史的读取与拓扑分页**：10 万～100 万+ 提交的大仓（如 `torvalds/linux`、大型 monorepo）首次加载、revwalk、按拓扑/时间排序、分支图（lanes/edges）计算。不能一次把 100 万个节点全算完并塞进内存对象树。
2. **工作区状态扫描（git status）**：数万文件 worktree + `.gitignore` + 文件系统事件风暴（IDE/编译器同时写几千个文件）。watcher 必须防抖合并、按目录/路径增量刷新，绝不能每次事件全量重扫并全量刷新 UI。
3. **Diff 的计算、语法高亮与视图虚拟化**：大提交/大 patch（几千到几万行变更）不能一次性创建几万个 UI 元素节点；Split / Unified 双模式同步滚动、词级（word-level）高亮、长行横向滚动/软换行、CJK 与 emoji 宽度计算。
4. **行级 / Hunk 级精确暂存（partial staging）**：Git 客户端区别于「只读日志查看器」的灵魂功能。这里有一个重要事实——**三家现成的 Diff 组件都不会直接替你写 `.git/index`**：
   - GPUI Kit 的 `Diff` 源码注释明确定位为 *"Readonly, virtualized patch display"*，提供 `selected_lines` 状态、`on_line_click`、`decorations`、`span_highlights` 等；
   - MyGo 的 `DiffView` 自带 hunk `Revert(i)/Accept(i)` 按钮，但它们作用在内存中的新旧 `Buffer` 文本上；
   - NSH 的 `DiffView` 提供 `revertHunk/acceptHunk`，但其文档明确说明：对 `patch` 模式（只显示片段）传入的 patch，hunk 变更保持在视图内、不会回写完整文件。
   
   所以**真正的核心自研资产是：「选中行/Hunk → 构造最小且合法的 unified patch（处理上下文、`\ No newline at end of file`、CRLF、重命名）→ `git apply --cached`（或写 blob + update-index）」引擎及黄金测试**。UI 组件负责把选区、事件和行信息暴露出来即可。
5. **长驻后台管道 vs 频繁 fork 子进程**：每次点提交都 spawn 一堆 `git show`/`git diff` 进程，在 Windows 上会被进程创建开销和杀毒扫描拖垮。高性能客户端普遍采用长驻 `git cat-file --batch` / `--batch-check` 进程池 + 纯内存对象读取（如 `gix`）+ 必要时调用 `git` CLI 处理 hooks/LFS/GPG。
6. **桌面工作台密度**：左侧仓库/分支/远程树、中间带泳道的 Commit Graph 列表、右侧 Diff（带文件列表可折叠/切换）、底部可拉出的交互式终端或提交面板、多标签 Dock 拖拽分栏、全局快捷键与命令面板。

---

## 4. 统一维度深度对比

### 4.1 架构、渲染与平台矩阵

| 维度 | GPUI（官方 0.3.0 + GPUI Kit 1.2.0） | CPUI（0.5.0） | MyGo（v1.0.0-beta.20） | NSH（v0.12.0） |
|---|---|---|---|---|
| 语言与模式 | Rust；组件用声明式 builder + `Entity<T>` 状态，`cx.notify()` 触发重绘；GPU 场景图即时绘制 | Rust **立即模式（Immediate Mode）**：每帧调用 `App::ui` 描述界面，稳定帧零分配，只做脏区域重绘 | **纯 Go、无 cgo**。1.0 已重构为 **保留模式（retained）+ 细粒度 signals**（pre-1.0 曾是立即模式），热路径节点用 32-bit 索引存于扁平 slice，GC 不扫描元素树 | Rust 核心响应式图（signal 驱动，组件函数只运行一次），上层可用 **纯 Rust** 或 **TSX（QuickJS JIT，沙箱）** |
| 像素由谁画 | GPU 自绘：macOS Metal、Windows DirectX 11 / wgpu、Linux wgpu（Vulkan/GL）、Web 走 WebAssembly（默认多线程构建需 nightly） | **纯 CPU 光栅化**：字形用 HarfRust/Skrifa，macOS 经 IOSurface、Windows DXGI flip-model、Wayland 直接 `wl_shm`、其余 softbuffer 提交；不创建 GPU context | **Native UI**：Metal（macOS/iOS）、D3D11（Windows）、Vulkan（Linux）、OpenGL ES（Android）自绘，三端桌面视觉完全一致；**也可同 App 混用系统 WebView**（WKWebView / WebView2 / WebKitGTK） | 各平台原生/平台绘制后端：macOS **AppKit** 原生控件、iOS **UIKit**、Android 原生 View、Windows **Win32 窗口 + Direct2D 绘制**、Linux **GTK 4 控件**、Web 输出 HTML/CSS、另有 TUI 与 **GPUI 嵌入后端** |
| 桌面平台成熟度 | macOS/Windows/Linux/FreeBSD 原生；Linux Wayland/X11 均有支持，但拆仓初期 Wayland/wgpu 窗口与 EGL 问题在 issue 中较集中（需打 README 给定的 `calloop`/`khronos-egl` `[patch]`） | 官方路线图标注 macOS 13、Win 10、Linux（glibc 2.28）均「已验证」；但项目本身仅 5 周历史 | macOS/Win/Linux 三端支持；**跨编译最省事**（无 cgo，Linux runner 可构建 Windows 包）；Linux WebKitGTK 默认关 DMA-BUF | macOS 14+、Win 10 1809+、**Linux 要求 GTK 4.14+**（注意：Ubuntu 24.04 LTS 默认仓库 GTK 为 4.12，需 Flatpak 或新源/自带 GTK） |
| 移动端 / Web | iOS **实验性**；WebAssembly 正式支持（Delta 浏览器版即由 GPUI WASM 驱动） | iOS 16 / Android 8 **实验性，仅在模拟器验证**；实机支持排在路线图第一优先级；Web 非正式目标 | **iOS / Android 正式支持**（WebView 或原生 GPU UI） | **iOS 15+ / Android 8+ 正式支持**（原生控件），Web 支持 |
| 无障碍 / IME | AccessKit；IME 与文本编辑来自 Zed 同源打磨 | AccessKit；IME、CJK/RTL 断行、双向文本、emoji 整形做得很细（更新日志可见大量 CJK/IME 修复） | 内置屏幕阅读器支持（三端角色/焦点/值）；IME 文本输入完备 | 原生输入法/系统文本选择/屏幕阅读器是核心卖点（macOS/iOS 上最自然） |
| 版本稳定性 | GPUI pre-1.0，**官方明示会有破坏性变更**，不保证 MSRV（跟随最新 stable Rust）；`gpui-kit` 精确锁定 `gpui = "=0.3.0"` | 0.x 语义化版本：修订号兼容，次版本（如 0.5→0.6）**允许破坏性变更**；MSRV 1.89 | `v1.0.0-beta.20` 仍为 beta，Native UI 1.0 重写后接口仍在快速演进 | 有正式向后兼容承诺，但主要靠独立仓 `longbridge/nsh-compat` 冻结**编译产物的模块/组件 props/TS 类型/包格式**；**Rust 源码级 builder API 仍处 pre-1.0 演进期** |

### 4.2 面向 Git 客户端的「现成武器库」对比（决定开发速度的关键）

| 能力 | GPUI + GPUI Kit 1.2.0 | CPUI 0.5.0 | MyGo 原生 UI | NSH 0.12.0 |
|---|---|---|---|---|
| 虚拟化列表 / 大表格 | `uniform_list` / `list`；GPUI Kit `DataTable`（固定/可调列宽、排序、单元格选择，宣称数十万行）与变高虚拟 List | `ui.list`（100 万行滚动帧成本恒为 ~0.01ms）、`ui.table`、`ui.tree`、`estimated_row_height` 变高支持 | `ui.List`（固定 `RowHeight` 或 `EstimatedRowHeight` 变高、`Overscan`）、`ui.Table`、`ui.Tree`、`ui.GridView` | 回收复用 `List`（sticky header 等）、`DataTable`（100k×20 实测首帧 ~3ms macOS / ~9ms Linux，滚动步进 0.1ms） |
| 代码编辑器 | GPUI Kit `input` 编辑器体系：`ropey` Rope、`display_map`（折叠/软换行/bidi/装饰/spacer）、LSP（诊断/补全/hover/inlay/重命名等）、Tree-sitter（依赖存在且 README 标称 20 万行稳定）与 syntect | **无内置代码编辑器**。提供底层积木：`Frame::cell_char` / `cell_text` / `cell_ligatures` 等宽字符绘制、`Canvas::ime` 自绘编辑器输入法接入、`text_input().highlight()` | `ui/editor` 包（仿 Zed 设计）：持久化 rope buffer + 跨线程只读 `Snapshot`，宣称百万行如十行般滚动编辑，多光标/折叠/查找/补全/hover/inlay，内置 35+ 行级词法器，支持自定义后台 `HighlighterFunc` 接 tree-sitter | `Editor` 组件：内置 50+ 语言（`syntect`），只创建可见行；支持 `register_highlighter` 注册自定义 tree-sitter 高亮（后台线程 + 时间预算）；超 20,000 字符的长行关闭内置高亮，不换行时超 10,000 字符视觉折叠显示 `⋯`（文本本身完整） |
| 现成 Diff 视图 | `gpui_kit::diff::Diff`：Split / Unified、`syntax_highlight`、`soft_wrap`、hunk 折叠分隔、行号、批注 `annotations`、装饰 `decorations`、自定义词级高亮 `span_highlights`、行选区状态与点击事件、冲突块 `DiffConflict` 数据。**本体只读**，行级暂存需自己用选区拼 patch | **无内置 Diff 视图**，需基于 `ui.list` / `ui.custom_area` 自行实现双栏对齐、词级 diff、折叠、选区 | `editor.DiffView`：`DiffSplit` / `DiffUnified`、Split 连接线（connectors）、词/字符级内联高亮、上下文折叠与展开、`IgnoreWhitespace`、**超 1 万行或 1MB 自动后台线程算 diff**（`Comparing()`）、`ParsePatch` / `SetPatch` / `SetPatchFiles`（支持 git rename/copy/mode/binary）、行选区 `LineSelection`、合并冲突 `LineActions`、行内评论 `Annotations`、滚动条变更标记 | `DiffView`：使用 **`imara-diff`**（histogram + git indent heuristic，与 Git 默认 diff 算法同源），Split / Unified、词级高亮、`patch` 直接解析 `git diff` / `format-patch`（多文件、rename/mode/binary 摘要、按文件折叠）、软换行、行选区 `setSelectedLines` / `onLineSelectionChange`、批注/decorations、概览标尺、hunk `revertHunk/acceptHunk`（对完整双文本模式生效） |
| 分支泳道图 / 自定义绘制 | `canvas` + 自定义 `Element`（`paint_quad`、路径、自定义 shader），适合自绘高性能 Commit Graph 连线层叠在虚拟行上 | `ui.canvas` 或 `ui.custom_area`（CPU 路径/多边形绘制） | `ui` 自绘（`custom-widgets` / `drawing` painter、shader 插件） | `Canvas`（2D 指令原生回放）与 `Shader`（WGSL GPU shader） |
| 内嵌终端 | 官方核心无现成终端组件；需接 Rust PTY（如 `portable-pty`）+ 终端解析/自绘网格，或复用社区 crate（集成成本中等） | 无内置终端模拟器（有等宽 cell 绘制原语） | **官方插件自带终端**：运行时加载 `libghostty-vt`（无 cgo），可在原生 UI 窗口中直接跑 shell/程序 | **内置 `Terminal` 组件**：自带 VT 转义序列解释与平台文本绘制、鼠标上报、IME；PTY 进程由 App 自己拉起并喂字节流（`onData` / `ref.write`） |
| Dock 工作台布局 | **GPUI Kit 强项**：可调整分割、可拖拽标签、嵌套 split 与边缘停靠、布局可序列化，另有 75+ 组件、命令面板/快捷键/菜单体系 | 有 `resizable` 分割面板、tabs、sidebar 等基础件，**无完整 IDE 级 Dock 系统** | 有 sidebar / 窗口 / 面板基础能力，但复杂 Dock 标签分栏不如 GPUI Kit 开箱即用 | 桌面多窗口/菜单/面板支持完善，但核心设计重心偏移动端原生导航 + 通用跨端视图，IDE 级 Dock 非主打 |
| 打包 / 自动更新 / 热更新 | 核心不含商业级安装器/更新器；可接第三方更新 crate（或参考 Zed 更新方案自研）；`gpui-kit` 聚焦 UI | `cpui-desktop` 有托盘/全局快捷键/单实例，`cpui-notify` 通知；系统原生菜单、深链仍在路线图中；打包文档有基础流程，自动更新需自研 | **全链路最省心**：内置 macOS dmg/签名公证、Win 安装器、Linux deb/rpm/PKGBUILD/安装脚本、**Sparkle 式内置自动更新窗口 + 签名校验**、深链、文件关联 | `nsh package` 输出各平台安装包、签名与 OTA/自动更新（`docs/ota-updates.md`、`app-updates.md`），并支持签名 TSX 热更新包（`.nshpkg`） |

### 4.3 实测性能数据与可比性说明（拒绝只看「高性能」宣传词）

#### A. 跨框架同场基准：`huacnlee/gui-bench`（2026-12-31 Linux 轮次）

来源：[huacnlee.github.io/gui-bench](https://huacnlee.github.io/gui-bench/)（数据文件已下载核对，run id `2026-12-31-linux-x64`）。
环境：24 核 Intel Core Ultra 7 270K Plus + Intel 核显，32GB RAM，Omarchy / Wayland，1280×800 @ **144Hz**，真实 Wayland 输入注入。
*披露说明：该 benchmark 由 Longbridge（NSH 与 GPUI Kit 的维护方）作者 huacnlee 维护，但同机公平运行并公开原始 `summary.csv` 与复现脚本。*

1. **100 万行虚拟列表场景（`list-1000000`）**——所有主流选手都满帧：

| 指标 | NSH (TSX) | NSH (纯 Rust) | GPUI Kit 1.2.0 | GPUI Kit (fast) | MyGo (beta) | Tauri 2.13 (对照) |
|---|---|---|---|---|---|---|
| 首帧启动 (ms) | 120.0 | 91.7 | 126.0 | 119.0 | 161.0 | 162.0 |
| 空闲 CPU (ms/s) | 0.273 | **0.251** | 1.10 | 1.22 | **0.413** | 118.0 |
| 空闲 RSS (MB) | 104.0 | 97.3 | 93.8 | **62.3** | 89.7 | 344.0 |
| 滚动 FPS / p99 间隔 | **144 / 6.94ms** | **144 / 6.94ms** | **144 / 6.94ms** | 144 / 6.94ms | **144 / 6.94ms** | 132 / 6.94ms |
| 点击排序 (ms) | 914.0 | 40.2 | 24.4 | 33.2 | 186.0 | 221.0 |

> 注：上表 `click_sort` 的 MyGo、`gpui-kit-fast` 等项被 runner 标为 `noisy`（单次数值仅供趋势参考，不宜当作精确排名）。但 NSH-TSX（914ms）与 NSH-Rust（40.2ms）的巨大反差是一个明确信号：**TSX 模式下百万行排序等重计算不能放在 JS 侧跨 QuickJS 边界做，必须放到 Rust 扩展（nshm）或后台预计算索引**。NSH/GPUI Kit/MyGo 在 10K 和 1M 虚拟列表下均轻松跑满 144Hz。

2. **非虚拟化大列表场景（`3000`，3000 行 / 33,228 个元素，未用虚拟列表）**：

| 指标 | NSH (TSX) | NSH (纯 Rust) | GPUI Kit（默认写法） | GPUI Kit (tuned) | MyGo |
|---|---|---|---|---|---|
| 滚动 FPS | **144** | **144** | 12.3 | 10.9 | **144** |
| 打字响应 (ms) | 5.36 | 5.42 | 68.7 | 60.9 | 5.43 |
| 空闲 CPU (ms/s) | 0.347 | **0.265** | 48.9 | 47.8 | **0.594** |

**这组数据的真正启示（直接影响 Git 客户端架构纪律）**：
- **GPUI 的默认模型是「状态变 → `cx.notify()` → 重跑视图构建」**。如果开发者图省事，用 `div().children(items.iter().map(...))` 把几千条提交或几千行 diff 直接铺进普通 `div`，帧率会立刻崩到 12fps。**用 GPUI 必须强制一切大集合走虚拟化 `list` / `DataTable` / 自定义虚拟 Element**，并在 Code Review 中作为硬性门禁。
- 反过来，NSH 与 MyGo 的细粒度 signal/binding 机制天然避免了「改一行重跑全屏闭包」，在非虚拟化场景容错率更高。注意表中 `gpui-kit-tuned` 只把 **live 更新**帧率从 12.3 拉到了 137 fps（`live(fps)` 列），而该非虚拟化列表的**滚动**帧率仍为 10.9 fps（未 tuned 版为 12.3 fps）——说明 GPUI 系优化交互刷新可以改善局部更新，但**大列表滚动仍然必须靠虚拟化组件，不能指望调优非虚拟列表**。

#### B. CPUI 官方自测数据（Apple M4 Pro，macOS 27，release）

- 800×600 空闲内存 **28 MB**（对比同机纯 AppKit 空窗口 19 MB），启动到窗口可见 **52–69 ms**，`hello` 可执行文件 **3.01 MiB**，空闲 5 秒 0 帧。
- 离屏帧耗时 p95：10 万行列表滚动 **0.202 ms**、6K 全屏列表滚动 **0.613 ms**、一万行多行输入框键入 **0.946 ms**（且更新日志显示 10 万行文本编辑只重排变更段落，约 1.5 ms/次键入）。
- 其官方对比页中 CPUI 每帧 CPU ~0.37–0.48ms 优于 GPUI 0.2.2 的 ~2.0ms —— **但 CPUI 官方自己明确列出了局限**：测试界面只有一行中文+按钮+输入框，极度有利于局部重绘；只统计进程 CPU 不含 GPU/窗口服务器开销；对比脚本未放进仓库无法直接复现；测量时 GPUI 还是 0.2.2。
- 另一个关键约束：CPUI 是立即模式，**不虚拟化的 `ui.scroll()` 滚 10 万行要 49ms/帧**；且它明确把「需要 GPU 的内容」列为非目标，「小型编辑器和查看器」才是它的设计甜区。

#### C. NSH 官方性能报告（M6 Mac mini 与 Linux 桌面）

- 冷启动到窗口上屏 **146–165 ms**（同机纯 AppKit 为 132–139 ms），footprint **26.4 MB**，空闲 CPU **0%**（完整 runtime 未裁剪可执行文件约 43.7 MB，`nsh package` 打包后更小）。
- 10,000 行 `List` 窗口内滚动帧 p95 **1.26 ms**（macOS）/ **2.11 ms**（Linux）；10 万×20 列 `DataTable` 滚动帧 p95 **2.7–4.4 ms**（macOS）/ **2.0–2.6 ms**（Linux）。

---

### 4.4 第五候选补充对比：NSGo（应用户要求加入，2027-01-01 核实）

**项目事实（官方仓库 / 文档 / 源码核实）**：[nsgo-dev/nsgo](https://github.com/nsgo-dev/nsgo)，ONEO（oneo.me）出品，创建于 2026-10-21，最新 `v0.8.0`（2026-12-28 发布），约 1.2k★ / 120 fork，2027-01-01 仍在活跃提交，约 364 个 open issues；**Apache-2.0**（LICENSE 原文与组件注册表均已核对）。Go 后端（引擎、响应式图与布局在 Go），**各平台用原生控件渲染**：iOS / tvOS / watchOS / Android / macOS / Windows / Linux / Web 全支持，鸿蒙与微信/QQ/支付宝/抖音小程序为实验性。构建要求 **Go 1.27.5+**（官方 README 核实）。官方对比页明确定位：「**NSGo 移植了 NSH 的设计**；选 NSH 是为了更成熟的项目、GPUI 后端或 32 位 Android」，并自认弱点为「生态小」「各平台原生控件略有差异」「TSX 解释执行较慢」。官方基准称桌面计数器应用打包约 8MB、启动最快。

**对 Git 客户端最重要的核实：第一方组件库（全部 Apache-2.0；样式层组件可整体 `nsgo add` 复制进应用）**：

| 组件（`base/` 无样式层 → 注册表样式层） | 源码核实的实际能力 |
|---|---|
| `base/commitgraph` → `commit-graph` | 包文档：「为 Git 历史排版并绘制修订图：提交所在泳道与连向父提交的线」。逐行 `Graph` 组件按「每行一个、放进虚拟化列表」设计，泳道列数自适应行宽；`History` 支持合并提交折叠/展开（chevron 按钮 + `Fold`/`Layout` 算法）。`Layout` 为对传入切片的**单遍 O(N) 批处理**（泳道上限 `MaxLines=64`、uint64 位图追踪、行切片复用无逐行分配；仓库自带 `BenchmarkLayout` 等基准），但导出 API 无增量续算入口——百万提交需按 §6.3 的窗口化泳道算法自行分片喂数（注意跨片泳道 ID / 配色不延续） |
| `base/diff` → `diff-view` | Myers O(ND)（带 maxD 与约 32MB trace 单元上限，超限降级为粗粒度变更块）；`patch.go` 完整解析 `git diff` / `format-patch` / `diff -u`（rename/copy/增删/二进制、带引号路径、**`\ No newline at end of file` 精确记录**）；`review.go` 提供按行号选区（Shift 扩展且限制在单文件内）、`OnLineSelectionChange` 回调（Patch 模式回传**文件路径 + 行号**，可直接对接 §6.2 暂存引擎）、行下批注 `Annotation`；带 scalability / bench 测试 |
| `base/editor` → `code-editor` | 完整代码编辑器：buffer / blocks、折叠、语法高亮、补全、IME composition、CJK 专项测试、inlay、无障碍（按包文件清单核实） |
| `base/dock` | 文档自述「**与 gpui-base 和 NSH 的 Dock 同构**」：中心区 + 左/右/下 dock、split 与标签组树、拖拽重排、缩放，**布局可持久化为 gpui-base 的 JSON 格式**；另有 Compact 模式（窄窗口/手机自动变抽屉 + 底部 sheet） |
| `base/datatable` | 官方文档：「百万行、粘性表头、固定列（含右侧固定）、排序、选择、列宽调整与移动」；带 perf / wobble 基准测试 |
| `base/terminal` → `terminal` | 基于 Ghostty 的 `libghostty-vt`（官方 terminal 文档核实：浏览器构建内嵌 WASM 版；Linux 可用系统库或随应用分发 / 内嵌的库），剪贴板、图形/图片、Ghostty 主题目录 |
| 另有 | `command.go` 命令面板、`tree`、`splitview`、`textview`、`popover` / `toast` / `shortcutinput` 等全套工作台件 |

**差异化定位（2027-01-01 复核修正）**：五家核实范围内，**现成 `commit-graph` 组件仅 NSGo 一家**（GPUI Kit 需用 canvas 自绘泳道、NSH 无 commit-graph 元素、MyGo 无、CPUI 无）；工作台件三家各有覆盖——**NSH 有现成 `DockArea`**（splits / 标签组 / 边缘 dock 的工作区组件）与 DataTable，GPUI Kit 有 Dock Layout 与 DataTable，NSGo 有 `base/dock`（布局可持久化为 gpui-base JSON 格式）与 `base/datatable`；MyGo 无工作台 Dock 与 commit-graph。其余 `diff` / `editor` / `terminal` 在 NSH / MyGo / NSGo 三家均有同级实现。`core.List` 行回收（RowType 池化、`RetainNearbyRows`、`MaxCells`）+ 细粒度 signal（组件只运行一次）继承了 NSH 的抗非虚拟化掉帧特性。

**必须接受的代价**：

- **项目最年轻且无稳定 API**（v0.8.0；官方原话「若要尽快在稳定 API 上发布，选成熟框架」）；单一厂商（ONEO）主导、生态小是官方承认的弱点。
- **组件是「复制进应用」而非版本化依赖**：`nsgo add diff-view` 把源码拷进 `components/` 并记录于 `nsgo-copy.yaml`，升级靠 `nsgo add diff-view@upgrade`（双方都改过的文件会拒绝并要求手工搬补丁），Apache-2.0 §4(b) 要求标注被修改的文件。对必然深度魔改 diff/graph 的 Git 客户端，代码归你所有反而合适，但这是与 GPUI Kit（crates.io 版本化依赖）完全不同的维护成本模型，需写入团队规范。
- **原生控件路线的三端像素一致性**与 NSH 同题（官方承认「各平台略有差异」）；Commit Graph 泳道连线在 AppKit / Win32 / GTK 控件上的绘制精度需真机验证。
- **Go Git 后端**与 MyGo 同题：`go-git` 大仓性能不如 `gix` / git CLI，仍按 §6.2「gix + CLI 混合」执行；NSGo 的 `nativeext`（桌面原生扩展，C ABI 进程内加载 Rust/C dylib、带 SHA-256 校验）是官方支持的逃生舱，可在不开 cgo 的前提下接 `gix` / libgit2。
- 一手风险输入：本机 minesweeper 项目 NSGo v0.6.0 spike 实测三目标 Socket.IO 全通，但 `nsgotest` 的 `Finger.Hold` 曾触发上游崩溃 bug；现 v0.8.0 的 issue 库检索不到同名问题（是否已修复未核实，Phase 0 用 `nsgotest` 复测确认）。


## 5. 选型结论与推荐理由

### 5.1 最终推荐：GPUI（官方独立仓） + GPUI Kit

**推荐组合版本（锁定，不用浮动版本）**：
- `gpui`：crates.io `=0.3.0`（官方 [zed-industries/gpui](https://github.com/zed-industries/gpui)，**Apache-2.0**）
- `gpui_platform`：crates.io `=0.3.0`（按 OS 开启 `font-kit` / `wayland` / `x11` 等特性）
- `gpui-kit`：crates.io `=1.2.0`（其内部已精确绑定 `gpui = "=0.3.0"`，避免双版本 GPUI 类型冲突）
- `gpui-fast`：暂不作为默认依赖，留作后续可选 feature 做 A/B 对比（在 gui-bench 中它 RSS 更低约 62MB，但部分指标标了 noisy，需实测自己的真实界面）。

**为什么是它（针对「性能好 + 跨平台 + Git 客户端」的三个核心理由）**：

1. **性能上限最高，且是四个选项中唯一在「大型代码编辑器」和「代码评审/Diff 协作产品」双线被生产级验证的 GPU 栈**。
   Metal / DirectX 11 / wgpu 直连 GPU，文本渲染与排版继承了 Zed 编辑器的基因（CJK、IME、等宽连字、大文件滚动）。Zed 把 GPUI 拆成独立仓的直接动力之一就是 Delta（评审/diff 密集型产品）和 WebAssembly 浏览器版——意味着「在浏览器里用同一套 Rust 代码跑 diff review」这条路 GPUI 已经跑通，未来你的 Git 客户端若要加 Web 只读评审页，不需要重写前端。
2. **GPUI Kit 1.2.0 几乎精准命中 Git 客户端的组件清单，省去最耗时的自研组件工作**。
   一张表对照需求：
   - 左侧仓库/分支/标签树 → GPUI Kit 虚拟 Tree / List + 内置 ContextMenu、图标；
   - 中间 Commit Graph 列表 → GPUI Kit 变高虚拟 List 或 DataTable（行内 `canvas` 画泳道连线）；
   - 多面板可拖拽分栏工作台 → **GPUI Kit Dock Layout**（序列化布局，75+ 组件，24k stars，经过 Longbridge Pro 商业桌面产品日活打磨）；
   - Diff 阅读 → `gpui_kit::diff::Diff`（Split/Unified、虚拟滚动、语法高亮、软换行、批注/装饰、冲突块结构、行选区状态），配合 `imara-diff` 计算词级高亮后通过 `span_highlights` 注入；
   - 文件内容查看/编辑、merge conflict 手动编辑 → GPUI Kit 完整代码编辑器（ropey + display_map + tree-sitter/syntect + LSP）；
   - 测试与无障碍 → AccessKit 内建 + 官方无头窗口 UI 集成测试。
3. **许可证干净（对商业闭源 Git 客户端友好）且社区势能强**。
   GPUI 与 GPUI Kit 均为 **Apache-2.0**。独立仓拆出仅三周即 9.5k stars，GPUI Kit 24k stars 且背靠 Longbridge 持续投入。相比 GPUI-CE 对生成式 AI 贡献的限制政策，官方 GPUI 仓库明确附带 `AGENTS.md` 与面向编码 Agent 的 skills，更契合用 AI 工具链开发的实际工作流。

**必须接受的代价（不回避）**：
- **Pre-1.0 API 变动**：升级 `gpui` / `gpui-kit` 时可能遇到编译破坏 → 对策：`=` 精确锁版本，每个升级单独开分支跑完回归测试再合并；业务层只通过少量自定义组件包装接触 GPUI 基础类型。
- **Root Cargo.toml 必须手写 `[patch.crates-io]`**：因为 Cargo 会忽略依赖内部的 patch。按官方 README 加上 `calloop`（限制 Linux 空闲回调风暴饿死输入事件）和 `khronos-egl`（防 Linux EGL 假成功 panic）等补丁。
- **Linux 是细节最多的平台**：Wayland 弹窗/多显示器缩放/wgpu 特定驱动 bug 需要在 Phase 0 就在真机验证，不能只测 Mac。
- **虚拟化是纪律而非自动获得**：见 §4.3 的 12fps 教训，团队必须遵守「任何超过一屏几十行的集合一律虚拟化」的铁律。
- **行级暂存需要自己写引擎**：`Diff` 是只读视图，hunk/行级暂存按钮与 patch 构造函数由我们自己实现（本来这一步在 NSH/MyGo 里也少不了对接 Git index，工作量差异主要在 UI 按钮布局，不在 Git 语义本身）。

### 5.2 备选方案的明确排位与适用条件（2027-01-01 加入第五候选 NSGo 后更新）

> 排位更新：就「桌面 Git 客户端」本项目而言——
> ① **NSH 升为第一备选**：与主方案同为 Rust，`gix` / `imara-diff` / `huacnlee/cargo` 工具链完全复用，diff-view / editor / terminal / data-table 现成且有兼容承诺；代价比原结论多了「桌面后端异构、Linux GTK 4.14 门槛、commit-graph 泳道图需自建（Dock 有现成 `DockArea`）」。
> ② **NSGo 为 Go 语言栈下的首选备选**：唯一现成第一方 commit-graph，另有 diff / editor / dock（兼容 gpui-base 布局 JSON）/ datatable / terminal；代价是项目最年轻、无稳定 API、复制式组件维护、原生控件像素一致性需真机验证。
> ③ **MyGo** 退为 Go 系第二：仍是「GPU 三端像素一致 + 混合 WebView」诉求下的有力选项。
> ④ **CPUI** 定位不变：观察 / 伴侣小工具。

1. **第一备选：NSH（纯 Rust 模板 `--template rust`，不引入 QuickJS）—— 已确认即 Native Shell（`longbridge/nsh`）**
   - 优势：`imara-diff`（与 Git 同源 histogram + indent heuristic）的 DiffView 与 syntect / tree-sitter Editor 现成；`DataTable`（10 万行 × 20 列滚动帧 p95 2–4ms 官方实测）、`Terminal` 与 `DockArea` 工作台（splits / 标签组 / 边缘 dock）内置；纯 Rust 模式零 JS VM；响应式引擎在 gui-bench 中空闲 CPU 最低（~0.25ms/s）、非虚拟化容错最好；macOS / iOS 用真 AppKit / UIKit 原生控件；`nsh package` 打包、签名与更新链路完整。
   - 为什么不是首选：三端桌面后端异构（macOS AppKit 原生控件、Windows Win32+D2D 自绘、Linux GTK4 控件），双栏 Diff 像素密度跨端一致要花功夫；Linux 硬性要求 **GTK 4.14+**（Ubuntu 24.04 LTS 默认 4.12）；**无现成 commit-graph**（GPUI Kit 需 canvas 自绘、NSGo 为第一方组件）；Rust builder API 仍处 pre-1.0（`nsh-compat` 冻结的是打包产物接口，非 Rust 源码 API）。
   - **何时直接选它**：想要「Rust 全栈 + 原生系统控件体验」，或移动端（iOS 15+ / Android 8+ 原生）与桌面同权重，或看重其 GPUI 嵌入后端作为桌面兜底。

2. **Go 系首选备选：NSGo（`nsgo-dev/nsgo`，v0.8.0，Apache-2.0）—— 组件最贴 Git 的一个（能力清单见 §4.4）**
   - 优势：第一方库同时提供 `base/commitgraph`（泳道 + 合并折叠）、`base/diff`（Myers + patch 解析 + 行选区 / 批注 / 无尾换行处理）、`base/editor`、`base/dock`（gpui-base JSON 格式布局）、`base/datatable`（百万行）、`base/terminal`（Ghostty）；纯 Go 无 cgo 一台 Mac 出全平台；约 8MB 桌面包与最快启动（官方基准）；原生控件带来系统级文本 / 滚动 / 无障碍 / IME；`nativeext` 可在无 cgo 下进程内加载 Rust/C 扩展接 `gix`。
   - 为什么排在 NSH 之后：项目最年轻（v0.8.0、无稳定 API、官方自认「生态小」）、单厂商（ONEO）、约 364 open issues；复制式组件维护的长期成本；Go Git 后端与 MyGo 同题；本机曾有 v0.6.0 spike 上游崩溃记录（见 §4.4）。
   - **何时直接选它**：团队确定主用 Go，且想要「开箱即得提交泳道图 + 工作台 Dock」，能接受早期框架的 API 变动与更高的上游跟进成本。

3. **Go 系第二备选：MyGo（原生 UI 模式 `ui` + `ui/editor`）—— GPU 三端像素一致 + 混合 WebView**
   - 优势：`editor.DiffView` 对 Git 语义最贴心（`ParsePatch` / `SetPatchFiles` / 后台大 diff / 连接线 / 行内评论 / 行选区）；GPU 自绘三端像素级一致；Ghostty 终端插件、Sparkle 式更新器、签名公证打包全内置；MIT；无 cgo 交叉编译省心；社区热度最高（9.2k★）。
   - 相对 NSGo 的差距：无第一方 commit-graph 与 Dock 工作台（泳道图与多面板布局要自建）；`v1.0.0-beta.20` 仍在 beta 快速演进（EGOIST 主导，API 变动风险高）；Go Git 后端同样需要 §6.2 的混合引擎。
   - **何时直接选它**：要求三个桌面端界面像素级完全一致，或明确要做「原生壳 + WebView 富页」混合架构。

4. **CPUI —— 不推荐作为旗舰主框架（维持原判）**
   - 纯 CPU 渲染 + 28MB 内存 + 局部重绘很优秀，但无 Diff / 编辑器 / 高亮引擎，立即模式需严格手工虚拟化；适合做「托盘常驻快速提交 / diff 预览」伴侣小工具或继续观察。

---

## 6. 推荐技术方案详细设计（基于 GPUI + GPUI Kit）

### 6.1 总体分层架构

核心原则：**UI 框架可替换、Git 引擎与视图解耦、一切耗时操作离开 UI 线程、一切大列表虚拟化**。

```text
┌──────────────────────────────────────────────────────────────────────┐
│                        UI Layer (GPUI 0.3.0)                         │
│  ┌─────────────┐  ┌──────────────┐  ┌───────────────┐  ┌───────────┐ │
│  │ Sidebar     │  │ Commit Graph │  │ Diff Pane     │  │ Terminal  │ │
│  │ 分支/远程/树│  │ 虚拟行+canvas│  │ GPUI Kit Diff │  │ (PTY自绘) │ │
│  └─────────────┘  └──────────────┘  └───────────────┘  └───────────┘ │
│        GPUI Kit Dock Layout + Command Palette + Keymap + Theme        │
├──────────────────────────────────────────────────────────────────────┤
│                 ViewModel / Session Layer (Rust Entities)            │
│   RepoSession（每个打开仓库一个 Entity，持有不可变快照 + 变更计数器）  │
│   - 只保存「当前可视窗口需要的切片 + 元数据索引」，不持有全量历史对象  │
│   - 接收后台批处理事件，合并后统一 cx.notify()（限频 ≤ 60 次/秒）      │
├──────────────────────────────────────────────────────────────────────┤
│                    Git Engine Layer (纯 Rust，无 UI 依赖)             │
│  ┌──────────────────────┐  ┌───────────────────┐  ┌────────────────┐ │
│  │ Read Path (读多写少) │  │ Write / Porcelain │  │ Diff & Patch   │ │
│  │ gix 读对象/commit/树 │  │ git CLI 执行器    │  │ imara-diff     │ │
│  │ 长驻 git cat-file    │  │ (hooks/GPG/SSH/   │  │ 行/词 diff     │ │
│  │ --batch 进程池       │  │  LFS/push/pull)   │  │ patch 构造器   │ │
│  └──────────────────────┘  └───────────────────┘  └────────────────┘ │
│  Watcher 层：notify + 800ms 防抖合并 + 路径级增量失效                 │
│  任务调度：tokio / smol 工作线程池 + 可取消任务句柄（切换 commit 即取消）│
└──────────────────────────────────────────────────────────────────────┘
```

### 6.2 Git 后端选型：不要押注单一库，用「三层混合引擎」

| 操作类型 | 推荐实现 | 为什么 |
|---|---|---|
| **批量读历史 / 提交元数据 / commit-graph** | `gix`（gitoxide，纯 Rust，MIT/Apache-2.0）直接读 commit-graph 与 packfile；辅以 `git rev-list` 结果缓存校验 | 避免每次 fork 进程；可精确控制只读前 N 条与按 generation cutoff 截断 |
| **批量读 blob / tree 内容（diff 原料）** | **长驻 `git cat-file --batch` 与 `--batch-check` 子进程池**（每个仓库保活 2–4 个，通过管道流式复用） | 这是 GitKraken / Fork 等高性能 GUI 的核心技巧：既享受原生 git pack delta 解压的高性能与 100% 格式兼容，又免去每文件 fork 进程开销 |
| **行级与词级 diff 计算** | `imara-diff`（histogram + git indent heuristic，NSH 同款）对解码后的文本流计算 | 纯 Rust、可控超时与最大行数阈值；超过阈值（如 >20MB 或单行 >20k 字符）降级为纯行 diff 或二进制提示，保护 UI |
| **status 扫描** | Phase 0 对比 `gix` status 与 `git status --porcelain=v2 -z --untracked-files=normal`（开启 Git fsmonitor / index 加速特性） | 直接用系统 git 的 fsmonitor / untracked cache 往往最快；最终选 benchmark 胜者并支持配置切换 |
| **所有写操作：add/commit/stash/checkout/merge/rebase/tag/push/pull/fetch** | **系统 `git` CLI 子进程**（参数数组传递，绝不拼 shell 字符串防注入） | 完美继承用户的 `.gitconfig`、hooks、GPG 签名、SSH agent、Git Credential Manager、Git LFS、submodule、partial clone promisor。用纯库代替 CLI 做写操作是 Git GUI 最常见的翻车根源（丢 hooks、GPG 失败、LFS 指针写坏） |
| **凭据与交互（HTTPS 账号密码/token、SSH passphrase、GPG pinentry）** | `GIT_TERMINAL_PROMPT=0` + 自定义 `GIT_ASKPASS` 小助手进程（或本机 IPC socket 回调主程序弹窗）+ OS Keychain（`keyring` crate）存 token；SSH 走系统 ssh-agent / `SSH_ASKPASS` | 不卡死后台线程等待看不见的终端提示；凭据明文绝不写日志/崩溃报告 |
| **文件监听** | `notify` crate 监听 `.git`（排除 `objects/` 临时写锁噪音与 `index.lock` 抖动）与工作区；合并 500–1000ms 内事件，区分「HEAD/refs 变了」与「工作区文件变了」 | 防止仓库内跑构建或 rebase 时 UI 陷入无限刷新 |

### 6.3 核心视图与性能设计

1. **Commit Graph 分支泳道图**：
   - 采用**窗口化（Windowed）泳道布局算法**：后台流式读入提交（按 `--topo-order` 或 generation 序），只为当前已加载区块维护「活跃分支泳道状态机」（lane assignment + 跨行边连接信息压缩为 u32 bitmask / 区间引用）。
   - 滚动位置跳转（jump to commit / 跳到分支头）时，直接从最近快照点恢复泳道状态，不重算全历史。
   - UI 渲染：GPUI 虚拟 `list` 按可视范围回调生成行视图；泳道连线层用一个覆盖在列表上的自定义 `Element`（或每行轻量 `canvas`）绘制圆点、竖线、合并弧线（Bezier path），只画可视行 ± overscan。10 万提交列表常驻内存控制在几十 MB。

2. **Diff 视图管线**：
   - 选中 commit 后，**立即取消上一个未完成的 diff 任务**（generation/epoch 令牌，防止快速点击提交时旧结果覆盖新结果）。
   - 先用 `--stat` / numstat 轻量拉取文件变更列表（几百个文件也能毫秒级显示左侧文件树）；文件 Diff 按需惰性加载。
   - 默认上下文 3 行，未变更行折叠；需要「Expand all / 全文件视图」时后台流式生成对齐行索引，再交给 GPUI Kit 虚拟 `Diff` 渲染。
   - **行/Hunk 暂存引擎（核心自研模块 `diff-patch`）**：
     - 从 `Diff` 的选中行范围（或自定义 hunk 按钮传入的 hunk id）映射回 `DiffLinePosition`（old/new 行号）；
     - 构造只含目标变更行的合法 patch（保留必要的上下文或配合 `git apply --cached --recount` 处理行号偏移；对「多段交叉选择/只暂存部分删除」这类情况，采用「基于当前 index blob 生成目标内容 → `git hash-object -w` → `git update-index --cacheinfo`」的精确对象写入法，辅以锁与回滚保证原子性）。
     - *为什么准备两种路径*：`git apply --cached` 快且通用，但在多段交叉选择时构造 patch 容易出错；「读 index 当前版本 → 应用选定 edits → 写新 blob → 更新 index entry」在数学上最严谨，Git GUI 高端玩法（部分行暂存的精细实现）常用此法。方案中封装统一 `stage_selection(file, selection, target: Stage|Unstage)` API，两种策略内部按情况选择。

3. **异步与 UI 线程纪律（GPUI 特有）**：
   - GPUI 有自己的 executor（`cx.spawn` 在主线程跑轻量 Future，`cx.background_executor()` 跑 CPU/IO 阻塞任务；也可嵌入 tokio runtime 通过 bridge 使用）。
   - 后台线程产出的数据**按块（chunk，例如每 1,000 条提交或每 16ms 一批）通过 channel 发给主线程 Entity**，主线程批量 append 后只调一次 `cx.notify()`。严禁每读到一行 commit 就 notify 一次。
   - 日志、锁文件、子进程 stdout/stderr 读取全部放后台线程；绝不在事件回调里同步 `wait()` 子进程。

4. **GPUI 工程化注意点（提前写进脚手架）**：
   - `Cargo.toml` 精确锁定：`gpui = { version = "=0.3.0", ... }`、`gpui_platform = { version = "=0.3.0", default-features = false, features = [...] }`、`gpui-kit = "=1.2.0"`。
   - 带上 GPUI README 要求的根级 `[patch.crates-io]`（`calloop` 与 `khronos-egl` 指定 rev）。
   - GPUI 官方 pre-1.0 不承诺 MSRV（跟随最新 stable Rust）。CPUI 的基准说明里曾提到 GPUI 0.3.0 需要 nightly，而 GPUI 官方 README 写的是「跟随最新 stable，仅 Web 多线程默认构建需 nightly」——**Phase 0 第一天就用本机 stable `rustc 1.102` 在 Mac/Windows/Linux 三端实际编译验证桌面构建**。
   - CI 启用 `cargo deny check licenses` 与 SBOM 生成，把 GPL 依赖挡在门外（见 §8 R6）。

### 6.4 性能预算（验收指标，写进测试门禁）

以中等配置基准机为参考（Apple M2/M3 MacBook Air/Pro 16GB，Windows x86 中端 i5/Ryzen 5 + 核显，Linux Intel iGPU Wayland）：

| 场景 | 目标指标（P0 硬指标） | 测量方式 |
|---|---|---|
| 冷启动到主窗口可交互（热缓存） | macOS ≤ 250 ms；Windows ≤ 450 ms；Linux ≤ 400 ms | 进程启动时间戳到首帧提交后埋点，自动跑 10 次取中位数 |
| 打开 10 万提交仓库，首屏 Commit Graph 可见 | ≤ 300 ms（先显示首屏，后台继续加载历史） | 合成基准仓库（带分支合并拓扑）自动脚本 |
| 历史列表 / 文件树滚动 | 120Hz 屏 ≥ 110 FPS（60Hz 屏满帧），帧耗时 p99 < 16ms，滚动过程 0 主线程 IO | GPUI 内置帧 overlay / `gpui` profiler + 自动滚轮脚本 |
| 切换普通 commit（diff ≤ 2,000 行） | 点击到 Diff 上屏 ≤ 80 ms（命中缓存 ≤ 16 ms） | UI 集成测试注入点击，测 entity 更新至下一帧时间 |
| 打开大 Diff（50,000 行变更） | 首屏骨架 ≤ 150 ms 出现；全量解析/高亮后台渐进完成，不阻塞滚动；切换走不卡 | 构造大型 patch 基准样本测试 |
| 工作区 50,000 文件下连续编译写入文件 | 主线程无掉帧尖峰；status 合并刷新间隔 ≥ 500ms，不会每秒闪屏几十次 | watcher 压测脚本 + 帧耗时采样 |
| 长驻内存 | 打开大仓静置 10 分钟 RSS 增长稳定（无泄漏），常规工作集 ≤ 300–500 MB（不含已缓存的文件内容大 buffer） | RSS / footprint 定时采样 + heap profile |
| 崩溃安全 | 所有 Git 写操作失败不损坏 index/worktree；遇到 index.lock 给清晰提示与重试 | 故障注入测试（磁盘满、权限拒绝、进程中途 kill） |

---

## 7. 分阶段实施计划

### 阶段划分总览（按 2–3 名 Rust 工程师全职估算；单人 + AI 编码建议乘 1.5）

| 阶段 | 周期 | 核心目标 | 交付物与退出标准（Gate） |
|---|---|---|---|
| **Phase 0：技术验证 Spike + 真实基准对决** | 第 1–2 周（10 个工作日） | 用真实 Git 负载验证 GPUI+GPUI Kit，并保留与备选（建议 NSH-Rust 或 MyGo）的最小对比基准，消除「纸面选型」风险 | ① 三平台能编译运行的最小壳子（提交虚拟列表、Split Diff、点击切换）；② 基准测试报告对照 §6.4 预算；③ stable rustc 编译验证与 `[patch]` 清单定稿；④ Go/No-Go 评审会确认最终框架 |
| **Phase 1：核心架构与只读闭环（MVP 骨架）** | 第 3–6 周 | 仓库打开/多标签、分支/远程树、Commit Graph 泳道列表、只读 Diff（Split/Unified）、工作区 status 文件列表 | 可日常打开自己真实项目查看历史与 diff 的 Alpha-0 内部构建；GitEngine trait 稳定；watcher 防抖合并工作正常 |
| **Phase 2：核心写操作与 Git 工作流闭环** | 第 7–11 周 | hunk/行级暂存与取消暂存、提交/Amend、分支增删/checkout/merge/rebase（含交互式 rebase 拖拽排序）、fetch/pull/push（流式进度与取消）、stash、tag、冲突解决器、reflog | Alpha-1 内测版：能完成 90% 日常本地+远程 Git 操作；**500+ 边界仓库 fixture 的暂存黄金测试全绿**（CRLF、无尾换行、rename、二进制、部分行重叠、submodule dirty） |
| **Phase 3：性能硬化、桌面体验与分发基建** | 第 12–15 周 | 命令面板（Cmd/Ctrl+K）、全局快捷键与 Vim 友好键位、内嵌 PTY 终端面板、blame 视图、文件历史、LFS/SSH/GPG/凭据助手、多窗口多仓库、主题定制；三大平台安装包/签名/公证/自动更新 | Beta-0 公测候选版：性能门禁 CI 通过；macOS 公证通过、Windows 代码签名、Linux deb/AppImage/Flatpak 就绪；崩溃上报与日志脱敏上线 |
| **Phase 4：公测打磨与 1.0 发布** | 第 16–20 周 | 历史搜索（作者/路径/文本/-S pickaxe）、GitHub/GitLab PR 状态徽标与 checkout（可选）、插件/外部编辑器集成、自动更新灰度策略、文档与快捷键速查表 | 1.0 正式版发布；核心崩溃率 < 0.5%，性能回归率 0；跨平台兼容矩阵公开发布 |

### Phase 0（前两周）详细执行清单 —— 强烈建议严格照此执行

Phase 0 是整套方案的风险兜底，不要跳过直接写大功能：

- **Day 1–2：环境、许可证与三端构建冒烟**
  - 创建 Cargo workspace，固定 `gpui = "=0.3.0"`、`gpui-kit = "=1.2.0"`、`gpui_platform = "=0.3.0"`，加入官方 `[patch.crates-io]`。
  - 用 stable `rustc`（本机 1.102）分别在 macOS arm64、Windows 11、Linux（Ubuntu 24.04 Wayland + Fedora X11/Wayland 容器/真机）编译 hello-window + 文本输入（测中文拼音 IME 组合框是否正常）。
  - 接入 `cargo deny` 许可证白名单（Apache-2.0 / MIT / BSD / ISC / Unicode 等），确认依赖树无 GPL/AGPL。
- **Day 3–5：Git 核心场景最小切片（只做 3 个视图）**
  - 准备基准仓库：`linux`（100 万+ 提交量级，或 `rust-lang/rust` / 自造 100 万提交合成仓库）+ 一个 50,000 文件的脏 worktree。
  - 实现：
    1. 后台流式读取前 10,000 条提交 + `canvas` 泳道线 + GPUI Kit 虚拟 List，测试滚动与跳转；
    2. 用 GPUI Kit `Diff` 加载 2,000 行和 50,000 行两种 patch（含中文注释/长行/CJK 混排），测 Split/Unified 切换、折叠展开与滚动；
    3. 实现一个最小「行选区 → `git apply --cached`」暂存按钮，验证选区行号映射与 `git diff --cached` 结果一致。
- **Day 6–8：备选对照组（可选但强烈推荐，最多花 2 天）**
  - 用同样数据切片，在 **NSH 纯 Rust 模板**（或 **NSGo** / **MyGo Native UI**）里复刻同样的「10 万提交列表 + 50k 行 Diff + 切换延迟」最小页，各跑 5 次取中位数；选 NSGo 时顺带用 `nsgotest` 复测 Finger.Hold 场景，确认 v0.6.0 上游崩溃是否已修。
  - 目的不是推翻推荐，而是量化「GPUI 的 pre-1.0 与虚拟化成本」在你的机器上到底比对手贵多少；同时验证 GPUI Kit `Diff` 的内置高亮对 50k 行的实际帧耗时（必要时关闭内置高亮、改用自己的后台分块 token 流 + `span_highlights`）。
- **Day 9–10：复盘与拍板**
  - 输出 §6.4 各项预算的实测对照表；若 GPUI 在 Windows 或 Linux 关键指标上未达标且 2 天内无法定位规避，则触发备选切换评审（首选切换 MyGo Native UI，因其 Diff 组件与跨端一致性最省心）。

### 目录结构建议（Monorepo / Cargo Workspace）

```text
git-client/
├── Cargo.toml                 # workspace 与精确依赖版本、[patch.crates-io]、release profile(opt-level=3 关键依赖)
├── deny.toml                  # cargo-deny 许可证与重复依赖检查
├── crates/
│   ├── app/                   # 二进制入口、窗口生命周期、菜单/托盘、更新器、单实例与深链
│   ├── git-engine/            # GitEngine trait；gix 读路径、cat-file 长驻池、git CLI 执行器、watcher 合并
│   ├── git-graph/             # 窗口化泳道拓扑算法（纯逻辑，带 property/fuzz 测试）
│   ├── diff-core/             # patch 解析、行/词 diff 调度、选区→patch 或 index-blob 重写暂存引擎
│   ├── viewmodels/            # RepoSession / CommitListModel / DiffModel（与 GPUI Entity 对接，限频 notify）
│   ├── ui-workbench/          # GPUI Kit Dock 布局、侧边栏、命令面板、快捷键 keymap、主题 token
│   ├── ui-graph/              # Commit Graph 行组件 + 泳道 canvas Element
│   ├── ui-diff/               # 对 gpui-kit Diff 的二次封装：工具栏、hunk/行暂存按钮、批注、冲突 UI
│   └── terminal/              # (Phase 3) portable-pty + VT 解析 + GPUI 网格绘制
├── benches/                   # Criterion 纯 Rust 基准 + GUI 自动化帧耗时/内存脚本
└── xtask/                     # 合成基准仓库生成器、打包/签名脚本、性能门禁 runner
```

---

## 8. 风险登记册与应对策略

| # | 风险 | 等级 | 具体影响 | 缓解与预案 |
|---|---|---|---|---|
| R1 | **GPUI / GPUI Kit pre-1.0 破坏性变更** | 高 | 升级依赖后代码编译不过或行为改变，占用开发时间 | `=` 锁死版本；只在每个迭代末尾评估升级；业务代码通过自有 UI 组件壳（如 `AppDiff`、`AppVirtualList`）隔离直接调用，改动收敛在一处 |
| R2 | **Linux 桌面碎片化（Wayland/wgpu 驱动、IME、缩放）** | 高 | Linux 用户遇到黑屏、闪烁、缩放模糊、输入法候选框错位 | Phase 0 即上真机测试 X11 与 Wayland；保留 README 的 `calloop`/`khronos-egl` `[patch]`；CI 用 GitHub Actions 多发行版 + 每周真机冒烟；调研兼容渲染降级开关 |
| R3 | **非虚拟化写法导致大列表掉帧** | 高 | 开发者顺手用 `for/map` 把几千行 diff 或提交铺进普通 view，`cx.notify()` 引发卡顿（gui-bench 实测可掉到 12fps） | 团队编码规范明令「超过 100 行/项的列表禁用非虚拟容器」；在 `ui-workbench` 只暴露虚拟列表组件给业务层；性能门禁测试包含 10 万行滚动帧率断言 |
| R4 | **部分暂存（partial stage）的 Git 边界语义错误** | 高 | 用户暂存结果与预期不符、CRLF 被改、index 与工作区错位 → 直接损害产品信誉 | 写操作 100% 通过原生 git 机制落盘；建立覆盖 500+ 极端案例的 fixture 库（CRLF/无尾换行/空文件/重命名且修改/多 hunk 相邻/文件模式变更/symlink/submodule/encoding），每次执行后比对 `git ls-files -s` 与 `git diff --cached` 黄金结果 |
| R5 | **子进程与网络交互卡死/挂起（凭据、GPG、SSH）** | 中高 | fetch/push 因后台静默等待密码输入而永远转圈 | 所有 git 子进程默认 `GIT_TERMINAL_PROMPT=0` + 自定义 ASKPASS 回调 + 显式超时与「取消」按钮（kill 进程树并清理锁文件残留检测）；GPG 走 pinentry 系统弹窗 |
| R6 | **许可证污染（误用 Zed 主仓 GPL 代码）** | 中高（法律） | 商业闭源产品若复制了 Zed 编辑器 GPL-3.0 模块代码会被传染开源 | **铁律：只允许依赖 `zed-industries/gpui`（Apache-2.0）与 `gpui-kit`（Apache-2.0）；严禁复制 `zed-industries/zed` 仓库内 `editor`/`project`/`git`/`workspace` 等 crate 的源码**。可参考其交互思路，但代码必须自己写或来自 GPUI Kit；CI 强制 `cargo deny` + 源码引用扫描 |
| R7 | **内置组件能力缺口（Diff 只读、终端需自建）** | 中 | Diff 不能直接在里面打字改代码；终端组件需要自己接 PTY 和网格绘制 | Diff 定位就是审查+暂存；需要改代码时跳转内嵌 GPUI Kit Editor（或调起外部编辑器 `code --goto` 等，做成可配置项）。内嵌终端放 Phase 3，先用底部只读流式 git 输出日志面板替代，降低前期投入 |
| R8 | **供应链 / 依赖编译补丁风险** | 中 | GPUI 依赖 `calloop`/`khronos-egl`/`font-kit` 等 git rev patch，若团队忽略 README 更新导致构建失败 | 在根 `Cargo.toml` 固定 rev 并写注释指向 GPUI README；每次升级 GPUI 版本时同步核对上游 README 的 Optional Dependency Patches 段落 |

---

## 9. 建议的最终决策一句话

> **桌面优先做一款对标 Fork / GitKraken 流畅度、但内存和启动更轻的高性能 Git 客户端：选「官方 GPUI `0.3.x`（Apache-2.0）+ Longbridge GPUI Kit `1.2.x`（Apache-2.0）」，配 `gix` + 长驻 `git cat-file --batch` + 原生 `git` CLI 写操作的三层混合 Git 引擎。** 先用 2 周 Phase 0 在 Mac/Windows/Linux 真机上验证 Diff 与百万级提交虚拟列表预算，达标即全力投入；若 Rust 不是硬约束而想要原生系统控件与移动端同权重，改选 **NSH**；若团队语言栈偏 Go：组件最全的 **NSGo** 优先（接受早期 API），要三端像素一致或混合 WebView 则选 **MyGo**。CPUI 只做伴侣小工具或观察。

---

## 10. 产品功能方案：多仓库工作台（2027-01-01 新增六大需求）

> 用户在选定「GPUI + GPUI Kit」主方案后追加六个产品需求。本节给出每一项的设计、数据模型、模块落点、范围裁定与安全不变量，并修订里程碑与工期。**范围裁定先行**：

### 10.0 需求总览、术语与范围裁定

| # | 需求 | 对应小节 | 裁定 |
|---|---|---|---|
| ② | 加载目录，扫描出目录下所有 git 仓库（排除 submodules） | §10.2 | **v1.0**（多仓库模式的地基，最先做） |
| ④ | 批量操作（对一批仓库 pull / push 等） | §10.4 | **v1.0**（复用扫描结果） |
| ⑤ | 快速同步（stash → pull --rebase / push → stash pop） | §10.5 | **v1.0**（Sync 是批量引擎里的一种 Operation） |
| ① | 分列式展示不同仓库和项目 | §10.1 | **v1.0 基础版**（Dock 多列 + 焦点分层），布局记忆随 Project 保存 |
| ③ | 强化 submodules 与 worktree 管理 | §10.3 | **v1.1**（v1.0 仅保证「不把 submodule 误当仓库」与可钻取打开） |
| ⑥ | 配置 AI 快速冲突合并 | §10.6 | **v1.1**（依赖冲突面板与 provider 安全设计） |
| ⑦ | AI 自动填写 Commit 信息（2027-01-01 追加） | §10.7 | **v1.1**（复用 §10.6 的 provider / keychain / 同意 / 脱敏设施，工期 +1 周） |
| ⑧ | 从系统拖拽文件夹到应用上打开（2027-01-01 追加） | §10.10 | **v1.0**（仓库目录直接开标签；非仓库目录交 §10.2 扫描） |
| ⑨ | 定时更新仓库 + 推送时远端有更新自动 rebase/merge（2027-01-01 追加） | §10.11 | **v1.0**（复用 §10.5 状态机与 §10.4 Operation；定时默认 fetch-only，推送自动同步默认 rebase） |
| ⑩ | 可配置定时 fetch 远端（2027-01-01 追加） | §10.12 | **v1.0**（先于 §10.11 定时更新仓库落地：先建定时 fetch 调度与配置基础设施） |
| ⑪ | 设置 / 偏好设置体系（对标主流 Git GUI 竞品设置，2027-01-01 追加） | §10.13 | **v1.0**（配置存储分层 + Preferences 面板 + 竞品设置项落地） |
| ⑫ | GitHub 内置集成增强（PR 等，2027-01-01 追加） | §10.14 | **v1.0**（认证 + PR 面板/checks/checkout → 评论审核/合并 → 通知与收件箱） |
| ⑬ | 提交/标签签名（GPG / SSH）与 GitHub Verified 状态（2027-01-01 追加） | §10.15 | **v1.0**（GPG 为主、SSH 同级可选；本地验证 + GitHub 公钥上传/Verified 徽标） |
| ⑭ | 多身份与仓库级配置（Profiles / 每仓库 SSH key）（2027-01-01 追加） | §10.16 | **v1.0**（身份档案 + 目录/remote 规则绑定 + 每仓 SSH key） |

**术语（全文统一）**：
- **Workspace**：一个被扫描的根目录（可加载多个）。
- **Project**：用户保存的「仓库集合 + 分列布局」快照，可一键恢复（对应需求①的“项目”语义）。
- **RepoSession**：一个已打开仓库的运行时实体（Entity），持有该仓库的模型与任务句柄。
- **RepoGroup**：{ main, worktrees[], submodules[] }——同一主仓下共享对象库的关联仓库集合（扫描与批量调度的核心模型，见 §10.2/§10.4）。

**工期影响（诚实核算）**：§7 的 20 周基线是单仓库客户端。六大需求中进 v1.0 的四项（扫描/批量/同步/分列基础版）预计 **+3～4 周**（2–3 人全职 → v1.0 约 24 周）；v1.1 三项（submodule/worktree 深管、AI 冲突、AI Commit 信息生成）约 **+5～6 周**（20 周基线 + v1.0 增量 3～4 周 + 本增量 5～6 周 → 约 **28～30 周**到全功能候选）。单人 + AI 辅助按 ×1.5。

### 10.1 分列式多仓库展示（需求①，v1.0 基础版）

- **交互**：基于 GPUI Kit Dock 的多列布局——每个打开的仓库占一列（列 = 该仓库的「提交列表 + Diff」纵向组合），列间可拖拽调整宽度、可折叠为标签；`Cmd/Ctrl+1..9` 切换列焦点；Project 保存「仓库集合 + 每列绑定的仓库路径 + 列宽与顺序」（扩展 Dock Layout JSON 的面板元数据字段 `repo_path`）。
- **性能预算（硬性）**：可见列上限 **6**；共享 watcher 调度器三档降频——焦点列=实时事件、可见列=慢轮询（默认 ≥2s 且防抖合并）、隐藏列=按需（切回时刷新一次）；**非焦点列绝不加载历史与 diff**，只保留轻量状态行（分支、ahead/behind、dirty 数）。
- **实现要点**：每列一个独立 `RepoSession` Entity + 独立虚拟列表；列级错误边界（单仓库损坏/锁死不影响其他列）；列头显示仓库名 + 分支 + 状态 chips，点击跳转该仓库全视图。

### 10.2 目录扫描与仓库发现（需求②，v1.0）

- **下探规则（明确选定的规则）**：**发现仓库根即停止下探**。一个不进入已发现仓库的扫描器天然看不到其 submodules 与嵌套仓库，直接满足「不是 submodules」的诉求，且最省时。`.git` 分类仅用于给已发现的仓库打标记，不再向下触发遍历。
- **仓库识别**：目录含 `.git` **目录** → 普通仓库；含 `.git` **文件** → 读首行 `gitdir: <path>` 做纯路径解析（不 spawn 进程）：指向 `<主仓>/.git/worktrees/…` → **linked worktree**；指向 `<主仓>/.git/modules/…` → **submodule**（不进仓库列表，记录到 RepoGroup 关系）；指向其它 → 归为普通仓库，打开时用 `git rev-parse --show-toplevel` 复核。bare 仓库默认排除（可配置）。打开仓库时以 `git worktree list --porcelain` / `git submodule status` 为权威复核（porcelain 字段细节 Phase 0 实测确认）。
- **安全与速度**：`(dev, ino)` 集合防符号链接环；默认剪枝清单 `node_modules`、`target`、`build`、`dist`、`.cache`、`vendor` 等 + 用户自定义 glob（设置里可改）；深度上限可配置（默认不限，靠剪枝控制）；并行遍历 + 扫描结果缓存（应用数据目录 JSON/SQLite）+ 根目录 watcher 增量重扫（防抖 2s）。
- **预算**：10 万目录首次扫描 < 5s（Phase 0 在真实大目录上校准）。
- **UI**：仓库列表面板（每行：名称、相对路径、分支、ahead/behind、dirty 数 chips），支持过滤搜索与按目录分组；右键「打开为分列 / 打开为全视图 / 从 Workspace 移除」。

### 10.3 Submodules 与 Worktree 管理（需求③，v1.1）

- **数据模型**：`RepoGroup { main, worktrees[], submodules[] }`。worktree / submodule 在仓库列表中以「关联条目」呈现，可一键**钻取为独立 RepoSession**（多列里作为一列打开）；同一 RepoGroup 的会话共享同一 gitdir 的 `git-engine` 句柄与对象缓存。
- **Submodule 操作**：列表与状态（`git submodule status`）、init / deinit、update（`--init --recursive` 可控递归深度）、URL sync、指针变更视图（旧 SHA → 新 SHA，附目标提交信息）、跨仓库批量 update（接 §10.4 批量引擎）。实现以 git CLI 为准（`gix` 的子模块覆盖面 Phase 0 核实后再决定读路径是否走 gix）。
- **Worktree 操作**：列表 / 添加（已有分支或新建分支）/ 移除 / prune / lock / unlock（显示锁定原因）；**分支占用冲突**（git 拒绝同分支双 worktree）在 UI 上直接标注可用性；跨 worktree 批量操作（如「对所有 worktree 执行 rebase 到 main」）复用批量引擎。
- **调度红线**：同一 RepoGroup 的任何 git 任务按 **gitdir 串行**（共享对象库，两个并发 fetch 或 fetch+push 同库是真实冲突源）；不同分支的 worktree 列各自独立。

### 10.4 批量操作引擎（需求④，v1.0）

- **Operation 枚举**：`Fetch` / `Pull{strategy: Rebase|FFOnly}` / `Push{force_with_lease: 仅显式开启的仓库}` / `Sync`（§10.5）/ `Status` / `Stash`；每个 Operation 定义为精确的 git 命令序列（dry-run 即完整列出将执行的命令）。
- **预检分类器**：运行前逐仓库分类——dirty（untracked/hashed 修改）、detached HEAD、进行中的 rebase/merge、无 upstream、submodule 脏——**默认「跳过并标注原因」**，用户可在预检表里逐仓库改选策略（dirty：跳过 / 自动 stash / 失败）。预检表本身即 dry-run 报告。
- **调度**：每仓库互斥锁 + **按 gitdir 加锁**（RepoGroup 共享对象库）+ 全局并发信号量（默认 4–8，可配）+ 可取消任务句柄；任务事件流批量刷给 UI（限频 ≤ 30 次/秒）。
- **凭据**：**每主机串行化的凭据代理**——一次批量运行中同一 host 只弹一次窗（HTTPS token / SSH passphrase），结果在本次运行内复用；后台全程 `GIT_TERMINAL_PROMPT=0` + 自定义 ASKPASS。
- **结果与安全**：汇总表（GPUI Kit DataTable：仓库 / 操作 / 结果 / 耗时 / 错误摘要）+ 每仓库可展开日志 + 「重试失败项」+ 导出 CSV。**批量三不**：不删除任何东西、不 force-push（除非该仓库被显式开启 force-with-lease 开关）、绝不触碰用户选择集之外的仓库。

### 10.5 快速同步 Quick Sync（需求⑤，v1.0）

- **语义**：Sync = `pull --rebase` → **若本地领先才 push**；从不 force-push。可作为单仓库按钮与批量 Operation 两种入口。
- **守护状态机（按用户描述的字面序列实现）**：
  1. 有本地改动 → `git stash push -u -m "autobak:<时间戳>"`（**命名 stash**，崩溃后可寻回）；
  2. `git pull --rebase`；
  3. **仅当 rebase 干净完成** → push（无 upstream 则跳过并标注）；
  4. `git stash pop`（pop 冲突时 stash 保留不丢，转冲突解决器）。
  **冲突分支**：rebase 停止 → **不 pop**，仓库标记为 Conflict 状态并交给 §10.6 冲突面板；`rebase --continue` 完成后回到第 3 步；`rebase --abort` 后执行 stash pop 恢复原状。
- **可选策略（默认关闭）**：`git pull --rebase --autostash`——语义等价且步骤更少，abort 时 git 会自动重放 autostash（**该行为按 Phase 0 实测确认后再作为默认项**，v1 先用上面的显式状态机，保证与用户描述逐字一致、且每一步状态可见可恢复）。
- **push 被拒**：fetch → rebase → 重试最多 2 次，仍失败则停下交人工；**绝不自动 force**。
- **结果分类**：synced / fast-forwarded / rebased / conflict / skipped-dirty / auth-failed，逐仓库显示；Sync 复用批量引擎的 TaskQueue，因此「对一批仓库快速同步」天然免费获得。

### 10.6 AI 冲突合并（需求⑥，v1.1）

- **入口与展示**：rebase / merge / stash pop 冲突 → 冲突面板，提供**三方上下文**（ours / theirs / base，读 git index 阶段 1/2/3 内容），而非只解析冲突标记；展示层复用 GPUI Kit 的 `DiffConflict` 结构（§4.2 已核实 `crates/component/src/diff/conflict.rs` 存在）。
- **流程与安全不变量**：逐 hunk「AI 解决」→ provider 返回 `分辨率 + 理由 + 置信度` → **用户逐 hunk Accept / Reject / 手改** → 写入文件 → 用户点击才执行 `git add` → `rebase --continue`。**绝不自动 add + continue，绝不自动提交**；「Abort」始终可见。
- **Provider 可插拔（BYOK）**：OpenAI / Anthropic / DeepSeek / Ollama 本地等，设置里配置类型 / base URL / 模型；**API key 只存 OS keychain**；未配置 provider 时整个功能隐藏。
- **上下文安全**：三方有界上下文（冲突 hunk ± 50 行，可配）、单文件 ≤ 200KB、排除二进制与 lockfile；发送前应用可配置脱敏规则；**每仓库首次使用需明确同意**，并显示「本次将发送约 N 行到 <provider>」；temperature 0；要求结构化 JSON 输出并做 schema 校验，失败自动回退为「仅展示冲突」。
- **批量辅助**：「先解决平凡冲突」队列——空白 / 导入排序等启发式先分拣，AI 处理其余，逐 hunk 审核队列展示（可暂停 / 跳过）。

### 10.7 AI 自动生成 Commit 信息（需求⑦，2027-01-01 追加，v1.1）

- **入口与前提（硬性）**：提交面板「✨ 生成信息」按钮（`Cmd/Ctrl+G`）。核心规则：**上下文必须等于这次提交将写入的内容**，按提交路径分三支——① 普通提交：`git diff --cached`；② Amend：`git diff --cached HEAD~1` + 原提交信息（root commit 无 `HEAD~1`、merge amend 用 `HEAD^1` 的细节 Phase 0 实测）；③ `git commit -a` 等价路径：`git diff HEAD`。未跟踪新文件不在 `--cached` 里：明确提示「先暂存再生成」，或在上下文附 `status --porcelain` 的未跟踪文件名清单。禁用条件是「**算出的 diff 为空**」（含纯改信息的 amend），而非字面的「暂存区为空」；工作区脏但与本次提交无关的内容**绝不进入上下文**、不发请求（写成自动化测试）。
- **上下文有界（计入「将发送约 N 行」提示）**：`--stat` + 逐文件 unified diff，总量 ≤ 200KB；超限截断且**提示词中显式声明「以下内容已截断」**，防止模型对未见内容过度断言；排除 lockfile、二进制与生成文件；附最近 5～10 条提交主题作为仓库风格示例（conventional commits 与否、中英文、prefix 习惯自动检测）；可选附 `.gitcommitstyle` / CONTRIBUTING 规范片段。
- **输出**：结构化 JSON `{ subject, body?, type, confidence }`，schema 校验失败回退为纯文本解析；subject 长度遵循仓库历史惯例（≤50/72）。
- **流程不变量**：生成结果**只填充提交信息编辑框的草稿**——编辑框已有用户文字时不直接替换，进「草稿待确认」态（可对比、撤销、重生成：更简洁 / 更详细 / 换措辞）；**提交动作永远是用户触发**。
- **钩子与模板（Phase 0 实测项）**：`prepare-commit-msg` / `commit-msg` 钩子与 `commit.template` 会改写信息，且 `-m` 与 `-F` 传参下钩子行为存在差异——实现以 `-F`（临时文件）传参，UI 展示 git 实际写入的最终信息为准；相关行为断言 Phase 0 在带钩子的 fixture 仓库上实测后固化。应用自身**绝不自动 `--no-verify`**；`commit-msg` 钩子拒绝提交时**保留草稿并展示钩子输出**，而非通用报错。
- **安全三条**：模型**不得编造 issue / ticket 号与链接**（分支名中的编号可原样引用）；**不自动追加 `Co-Authored-By` 等 AI 署名 trailer**（仅用户显式开启时）；生成失败**静默回退**（可选规则模板：基于变更统计的「修改 X 个文件，新增 Y 行删除 Z 行」），**绝不阻塞或替代用户提交**。
- **草稿失效与缓存**：草稿**绑定生成时的暂存区树哈希**——生成后 index 再变化（如又暂存了新文件），提交时标记「该信息基于旧暂存内容」并提示重新生成（不阻塞用户强行提交）；结果按树哈希缓存（同一暂存内容不重复计费）；**批量场景只逐仓库人工审核**，不做「批量生成 + 批量提交」。
- **分期与复用**：v1.1；`ai-resolver` crate 扩展 `commit-msg` 能力，provider / keychain / 脱敏设施与 §10.6 完全共享，但**每仓库同意范围需显式覆盖「冲突合并」与「提交信息生成」两种用途**（不默认并入旧同意）；未配置 provider 时按钮隐藏（规则模板可配置关闭）。
- **测试**：mock provider 下验证——工作区脏未暂存不发请求、截断声明存在、schema 校验与回退、风格学习（conventional / 中文历史两套 fixture）、树哈希缓存命中。

### 10.8 模块落点、数据与测试

- **新增 crates**：`workspace-scan`（纯路径解析扫描器 + 剪枝 + 环防护 + 缓存）、`batch-engine`（Operation / TaskQueue / 预检分类 / gitdir 锁 / 凭据代理）、`ai-resolver`（provider trait / 提示词模板 / 脱敏 / token 预算）；`viewmodels` 扩展 `WorkspaceModel` / `RepoGroup` / `RepoSession`；`ui-workbench` 扩展多列布局与仓库列表面板。
- **设置存储**：Workspace 列表、剪枝规则、同步策略默认值、批量并发数 → 应用数据目录 JSON；AI key → OS keychain；Project 快照（仓库集合 + 布局）随 Dock Layout JSON 持久化。
- **测试资产**：扫描 fixture 仓库组（嵌套 / worktree / submodule / bare / 符号链接环）；同步状态机黄金测试（dirty、rebase 冲突、abort、pop 冲突四条路径，全部对临时仓库跑真实 git）；批量 dry-run 命令序列断言；AI resolver 的脱敏与上下文截断单测（provider 用 mock）。

### 10.9 全功能安全不变量（红线，Code Review 门禁）

1. 批量 / Sync 永不 `--force` push；`--force-with-lease` 仅在用户显式开启的仓库级开关下可用。
2. Sync 在 rebase 冲突时**绝不 pop stash**；stash 永远命名，可人工寻回。
3. 批量任务绝不触碰用户选择集之外的仓库；不执行任何删除类操作。
4. 同一 RepoGroup（同一 gitdir）的 git 任务严格串行。
5. AI 的任何写入（写文件 / git add / continue / commit）必须由用户确认——AI 生成的提交信息**只填充编辑框草稿**，绝不自动提交；模型不编造 issue 号、不自动加 `Co-Authored-By` trailer（显式开启除外）。
6. AI 上下文有界 + 脱敏 + 每仓库首次同意；key 只进 keychain。
7. 凭据交互每主机至多一次弹窗，永不把 token 写日志 / 崩溃报告。
8. 非焦点列不加载数据；watcher 三档降频；任何后台产出按块合并刷新 UI。

### 10.10 系统拖拽文件夹打开（需求⑧，2027-01-01 追加，v1.0）

- **交互**：从系统文件管理器（Finder / Explorer / Linux 文件管理器）把文件夹拖入应用窗口 → 打开为仓库标签或按目录加入 Workspace。
  - 拖入的就是 git 仓库（含 `.git` 目录/文件；worktree 与 submodule 按 §10.2 规则识别）→ 直接打开为仓库标签页（等同 §10.1/#16 的多标签打开）。
  - 拖入的是普通目录（不含 `.git`）→ 作为 Workspace 根交 §10.2 扫描器扫描并列出发现的仓库；显示「已添加 Workspace」或扫描结果提示。
  - 多个文件夹逐个处理；非文件夹路径忽略并给出明确提示。
- **落点反馈**：拖拽悬停时 drop 区域高亮；松手后显示处理结果（成功打开的标签 / 错误提示）。
- **GPUI 实现要点（已核实）**：GPUI 0.3 / gpui-kit 1.2 通过 `on_drop` + `ExternalPaths` 派发系统文件拖放（`gpui::FileDropEvent::{Entered, Pending, Submit, Exited}`，`ExternalPaths::paths()` 返回绝对路径）；`drag_over::<ExternalPaths>` 做悬停高亮（gpui-kit issue #3715 官方确认无需额外 Kit API）。Wayland 经 `FILE_LIST_MIME_TYPE` 支持（§8 R2 平台风险）。
- **边界与安全**：拖入路径只作为数据，不自动执行任何内容；扫描/统计在后台线程（§6.1 任务调度）不阻塞 UI；超大目录受 §10.2 剪枝与深度约束。
- **验收**：macOS Finder 与 Windows Explorer 真机拖入仓库文件夹 → 打开为标签；拖入含仓库的父目录 → 经扫描列出；悬停高亮与错误提示可见；不存在路径/非 Unicode 路径给出清晰错误不崩溃。

### 10.11 定时更新仓库与推送自动同步（需求⑨，2027-01-01 追加，v1.0）

> 交付顺序：先做 §10.12 定时 fetch 远端（需求⑩）；本节的定时更新在 §10.12 的调度/配置基础上叠加拉取与同步。

#### A. 定时更新（Scheduled Update）

- **配置**：全局默认（间隔 + 动作 + 策略）与仓库级覆盖（启用/禁用、自定义间隔/策略）；间隔预设 5/15/30/60 分钟 + 自定义值；配置持久化到应用数据目录 JSON（§10.8 设置存储）。调度落点：`crates/batch-engine` 调度器 + `viewmodels` 状态/配置。
- **调度**：后台调度器（§6.1 任务调度，应用运行期间常驻）；到点时多仓库**错峰（stagger）**避免 fetch 风暴；机器休眠/唤醒后按上次更新时间补算或顺延；共享 gitdir 锁（§10.9 红线 4）与全局并发信号量。
- **动作（默认最安全）**：`fetch`（默认，只更新远端引用，不改工作区）；可选「fetch 后按策略同步」= 复用 §10.5 Quick Sync 守护状态机（dirty → stash → pull --rebase → push → stash pop；冲突分支不 pop，交冲突面板）。
- **跳过与退避**：进行中的 rebase/merge/cherry-pick、无 remote/upstream、dirty（按策略跳过并标注或自动 stash）；网络失败退避重试（如 30s → 2min → 5min，不刷屏）；离线状态。
- **结果与反馈**：每仓库状态行显示「上次更新：时间 / 结果（updated N commits、up to date、skipped 原因、failed 原因）」；可选系统通知汇总（N 个仓库有新提交）。
- **安全**：定时任务仅 fetch / 快进 / Quick Sync 序列；绝不 force、绝不删除；凭据交互走 §6.2 凭据助手（每主机一次弹窗、`GIT_TERMINAL_PROMPT=0`）；绝不 `--no-verify`。

#### B. 推送时远端有更新 → 自动 rebase / merge

- **触发**：push 被拒（non-fast-forward / 远端领先），或可选「推送前先 fetch 对比」；策略可配置：`自动 rebase`（默认）/ `自动 merge` / `询问` / `不自动（仅报错）`，可按仓库覆盖。
- **流程**：fetch → 远端领先 → 按策略 rebase 或 merge → 成功 → 重试 push（最多 2 次，对齐 §10.5）；冲突 → 停止并转冲突面板（§10.6 / 冲突解决器），绝不自动 add/continue/force；用户解决冲突后由用户触发继续与重试 push（v1 手动）。
- **安全红线（§10.9 补充）**：自动 rebase/merge 永不 force-push（`--force-with-lease` 需显式仓库开关）；不跳过 hooks；若 rebase 会重写已存在于远端的历史（本地含已被推送的提交）则改为提示不自动执行。
- **与 Quick Sync / 批量引擎的关系**：push 自动分解复用 §10.4 Operation 与 §10.5 守护状态机；结果分类同 §10.5（synced / fast-forwarded / rebased / conflict / skipped-dirty / auth-failed）。
- **验收**：本地 bare 远端集成测试——push 被拒后自动 rebase 成功推送（远端线性历史）、merge 策略产生 merge commit、冲突时停止不推送、策略「不自动」保留原失败提示；定时器测试（可注入时钟）：间隔调度、stagger、dirty 跳过、失败退避；配置读写 roundtrip。

### 10.12 定时 fetch 远端（需求⑩，2027-01-01 追加，v1.0）

> 交付顺序：本需求先于 §10.11 定时更新仓库落地——先建定时 fetch 的调度/配置/状态基础设施，定时更新（含拉取与 Quick Sync）在其上叠加。

- **配置**：全局默认（启用开关、间隔）+ 仓库级覆盖（启用/禁用、自定义间隔）；间隔预设 5/15/30/60 分钟 + 自定义值；配置持久化到应用数据目录 JSON（§10.8 设置存储）。
- **调度**：后台定时器（§6.1 任务调度）；多仓库错峰（stagger）；休眠/唤醒补算或顺延；共享 gitdir 锁（§10.9 红线 4）与全局并发信号量；不阻塞 UI。
- **动作**：`git fetch --all --prune`（或按配置仅 fetch 指定 remote）；只更新远端引用与远程跟踪分支，**不改工作区、不修改本地分支**。
- **跳过与退避**：无 remote 的仓库跳过并标注；网络失败退避重试（30s → 2min → 5min）不刷屏；离线状态。
- **结果与反馈**：状态行显示「上次 fetch：时间 / 结果（N 个新提交 / up to date / failed 原因）」；可选系统通知；与 ahead/behind 显示联动。
- **安全**：仅 fetch；绝不改动工作区/本地分支；凭据走 §6.2 凭据助手（每主机一次弹窗、`GIT_TERMINAL_PROMPT=0`）；绝不 `--no-verify`。
- **验收**：可注入时钟的定时器测试（间隔调度、stagger、无 remote 跳过、失败退避）；配置读写 roundtrip；真机：配置间隔后在临时仓库/本地 bare 远端上到点自动 fetch，远端引用更新且工作区不变。

### 10.13 设置 / 偏好设置体系（竞品调研，2027-01-01 追加，v1.0）

> 调研对象：Fork、GitKraken Desktop、GitHub Desktop、Sourcetree、Tower、Sublime Merge 的偏好设置（来源见本节末）。

#### 竞品设置项汇总（去重合并）

| 分类 | 竞品典型设置项 | 出处 |
|---|---|---|
| 通用 | 自动 fetch 间隔（0–60 min，0=关）、Auto-Prune、默认分支名（main）、默认克隆目录、记住标签页、初始提交数/显示全部提交/懒加载、Windows longpaths 与 AutoCRLF、删除 `.orig`、扩展日志、忘记所有凭据 | GitKraken、Tower、Sublime Merge、GitHub Desktop |
| Git 身份与配置 | 全局 `user.name`/`user.email` + 仓库级覆盖、提交/标签签名（GPG/SSH）、Git 可执行文件（内置 vs 系统）、Git 命令自定义环境变量、直接编辑 git config | Fork、GitHub Desktop、GitKraken、Sourcetree、Tower |
| 账户与 Profiles | Profiles（身份/集成/标签按 profile 隔离）、托管平台账号（GitHub/GitLab/Bitbucket/Azure DevOps）、SSH 密钥管理（生成/浏览/使用本机 agent）、忘记凭据 | GitKraken、Fork、GitHub Desktop、Tower |
| 外部工具 | 外部编辑器、外部 Diff/Merge 工具（内置支持列表 + 自定义命令与参数）、默认终端与自定义终端命令、Custom Commands/Actions（`$SHA`/`$FILE`/`$REPO`/`$BRANCH` 参数 + 快捷键）、AI agent 命令与提示词 | Fork、GitKraken、Sourcetree、Tower |
| 外观与编辑器 | 主题（浅/深/跟随系统）、日期时间格式、头像显示、提交图元数据、编辑器字体/字号/tab 宽度、语法高亮开关、行号、word wrap、不可见字符、diff inline/side-by-side、提交信息 ruler/spell check | GitKraken、GitHub Desktop、Tower、Sublime Merge |
| 仓库级 | 仓库身份覆盖、编码、Gitflow、hooks、LFS、submodule 自动更新、检测 submodule 为仓库、扫描深度、忽略规则、隐藏未跟踪文件 | Fork、GitHub Desktop、GitKraken |
| 确认与安全 | 破坏性操作确认（discard/force push 等）、Confirm Force Push、signoff、Stage checkboxes | GitHub Desktop |
| 无障碍 | 下划线链接、diff 勾选标记 | GitHub Desktop |

#### Bosk 设置体系设计

- **存储分层**：内置默认 ← 用户设置（应用数据目录 JSON，§10.8）← 仓库级覆盖（`.git/config` 兼容项写 git config；Bosk 专属项存仓库设置文件）；敏感值（API key/token）只进 OS keychain，绝不入 JSON。
- **设置面板**：`crates/ui-workbench` 的 Preferences（分组页签：General / Git / Accounts & Profiles / External Tools / Appearance / Repository / Advanced），带设置搜索（GitKraken 风格）、每项说明与「恢复默认」；仓库级入口：仓库菜单 → 本仓库设置。
- **首批落地（v1.0 P1）**：
  1. 通用：自动 fetch 间隔（接 §10.12/#61）、Auto-Prune、默认分支名、默认克隆目录、记住标签页/布局、删除 `.orig`、显示提交数/懒加载、Windows longpaths/autocrlf、忘记所有凭据
  2. Git：全局身份 + 仓库级覆盖、提交签名（GPG/SSH）、Git 可执行文件路径、自定义环境变量、git config 编辑
  3. 外部工具：外部编辑器（#46）、外部 Diff/Merge 工具、默认终端 + 自定义命令、Custom Commands/Actions（`$SHA`/`$FILE`/`$REPO`/`$BRANCH` + 快捷键）
  4. 外观：主题（#39）、日期格式、diff 字体/tab 宽度/word wrap/行号/语法高亮、diff inline/side-by-side、提交信息 ruler
  5. 账户 / Profiles（P2）：Profiles、托管平台账号、SSH 密钥管理
  6. 仓库级：与 §10.8 设置存储、§10.4 批量并发、§10.2 剪枝规则、§10.6/#54 AI 同意范围对接
  7. 无障碍
- **安全红线**：设置 JSON 不含密钥；外部工具命令以参数数组执行、不拼 shell；导出设置时脱敏提示。
- **验收**：设置读写 roundtrip（默认 ← 用户 ← 仓库级合并优先级）；设置搜索可命中；「恢复默认」；仓库级覆盖不污染其它仓库；重启保留；真机面板可用。

#### 调研来源（2027-01-01）

- [GitKraken Desktop Preferences](https://support.gitkraken.com/gitkraken-desktop/preferences/)；[GitHub Desktop 基本设置](https://docs.github.com/en/desktop/configuring-and-customizing-github-desktop/configuring-basic-settings-in-github-desktop)；[Sourcetree Embedded vs System Git](https://support.atlassian.com/sourcetree/kb/using-embedded-git-or-system-git-in-sourcetree)；[Fork 发布说明](https://fork.dev/releasenotes)；[Tower diff/merge 帮助](https://staging.git-tower.com/help/guides/integration/diff-tools/mac) 与 [Tower 发布说明](https://www.git-tower.com/release-notes)；[Sublime Merge settings 参考](https://github.com/alexzeitgeist/sublime-merge-settings)。

### 10.14 GitHub 内置集成增强（竞品调研，2027-01-01 追加，v1.0）

> 调研对象：GitHub Desktop 3.0（PR checkout / checks / 通知）、GitKraken（GitHub PR view / review / suggestion / merge）、Tower（账号 / PR 创建合并评论 / Graphite）、Fork，以及 GitHub 官方 API/OAuth 文档（来源见本节末）。

#### 竞品已有的 GitHub 能力（对标）

- **账号与认证**：浏览器 OAuth 登录 / 凭据服务；多账号与 GitHub Enterprise；SSH key 上传。
- **PR 面板**：PR 列表（open / draft / merged / closed 过滤与状态图标）；PR 详情（标题 / 描述 / reviewers / assignees / milestone / labels 可编辑）；PR diff 与文件列表；checks 状态（passed / pending / failing，失败项可 rerun）与点击跳转网页。
- **PR 操作**：创建 PR（从分支，draft 勾选）；checkout PR 到本地（含从 github.com “Checkout with GitHub Desktop” 入口）；评论 / 审核（approve / request changes、行内评论、GitHub suggestion 代码建议）；合入（merge commit / squash / rebase 三策略 + 删分支）；关闭 PR。
- **关联与状态**：分支 ↔ PR 关联徽标（侧栏、提交图）；已合并检测（含 squash / rebase merge，用于分支清理）；commit 消息里的 `#123` 链接到 issue / PR。
- **通知**：高信号通知（review requested / approved / changes requested / checks failed）；“My work” 收件箱（我的 PR、待我 review、assigned）。

#### Bosk 的 GitHub 集成设计（分阶段）

- **认证（P1）**：主流程 **OAuth 2.0 Device Flow**（`POST /login/device/code` → 显示 `user_code` 与 `verification_uri`（用户浏览器输入）→ 轮询 `/login/oauth/access_token`；注意 `interval` / `slow_down`、`authorization_pending`、`expired_token`、900s 过期；需在 OAuth App / GitHub App 设置里启用 Device Flow）。备选：Fine-grained PAT（最小 scope）与复用本机 `gh` CLI 已登录 token（`gh auth token`）。token 只存 OS keychain（绝不入 settings JSON / 日志）；支持 GitHub.com 与 GitHub Enterprise（host 级配置，多账号可选）；可选 GitHub App User Access Token（8h 短命 + device flow）。
- **API 客户端（P1）**：新 crate `crates/github`：GraphQL（PR 列表/详情/review/checks 聚合）+ REST（checks rerun 等）；ETag/条件请求缓存；rate limit（认证 5000/h）退避与 403/429 处理；token 不回显日志；错误分类（auth expired / rate limited / network）。
- **PR 能力（P1 核心，P2 完整，P3 通知与收件箱）**：
  - **P1**：PR 列表（按状态过滤）+ 分支 ↔ PR 关联徽标（侧栏/提交图/状态栏）+ PR 详情面板（元数据只读）+ checks 状态 + PR diff 查看（复用 diff-core/ui-diff）+ **checkout 到本地**（`git fetch <remote> refs/pull/<N>/head:refs/remotes/<remote>/pr/<N>`；fork PR 同样适用；可配 worktree 创建）+ “在浏览器中打开”。
  - **P2**：创建 PR（标题/正文/base/head/draft）、评论、行内评论、approve / request changes、GitHub suggestion、编辑元数据（title/body/reviewers/assignees/milestone/labels）、**合并**（merge commit / squash / rebase，尊重分支保护，用户显式确认，可删分支）、关闭 PR。
  - **P3**：checks 失败 rerun、高信号通知（review requested / approved / changes requested / checks failed，可点击跳到对应 PR/分支）、My Work 收件箱（跨仓库）、commit 消息 `#123` 链接、分支清理（merged PR 匹配检测 squash/rebase merge）。
- **安全红线**：token 只在 keychain，日志/崩溃报告/设置 JSON 永不出现 token；API 写操作（评论/审核/合并/创建 PR/关闭）必须用户点击确认，不自动执行；不绕过分支保护/必需 checks；合并前展示策略与实际影响；rate limit 退避；错误信息不回显 token。
- **测试**：HTTP 层用本地 mock server / 录制 fixtures（不联网）覆盖 Device Flow 全状态机（authorization_pending / slow_down / expired_token / access_denied）、PR 列表/详情/checks 解析、checkout refspec、rate limit 退避；真实仓库冒烟（手工/可选）。
- **验收（P1）**：设置面板连接 GitHub 账号（Device Flow 或 PAT），token 进 keychain 且日志无明文；PR 列表与分支徽标正确；PR diff 可看；checkout PR 成功且 fork PR 也可；checks 状态显示正确。

#### 调研来源（2027-01-01）

- [GitHub Desktop：Viewing a pull request](https://docs.github.com/en/desktop/working-with-your-remote-repository-on-github-or-github-enterprise/viewing-a-pull-request-in-github-desktop)；[GitHub Desktop 3.0 发布公告](https://github.blog/jp/2022-04-28-github-desktop-3-0-brings-better-integration-for-your-pull-requests/)；[GitKraken Pull Requests](https://help.gitkraken.com/gitkraken-desktop/pull-requests/)；[Tower Feature Overview](https://www.git-tower.com/features/all-features)；[GitHub OAuth Device Flow](https://docs.github.com/zh/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps)；[Checking out pull requests locally](https://docs.github.com/en/enterprise-server@3.23/pull-requests/how-tos/review-pull-requests/checking-out-pull-requests-locally)；[GitDesktop（gh CLI 方案参考）](https://github.com/gmifsud/GitDesktop)。

### 10.15 提交/标签签名（GPG / SSH）与 GitHub Verified 状态（需求⑬，2027-01-01 追加，v1.0）

> 调研来源：GitHub 提交签名验证文档、GitHub REST API（GPG keys / SSH signing keys / commit verification）、GitKraken Commit Signing、Tower Commit & Tag Signing、1Password/SSH signing 实践（来源见本节末）。

#### 事实与约束（已核实）

- GitHub 支持 **GPG / SSH / S/MIME** 三种提交与标签签名验证，徽标为 Verified / Unverified（vigilant mode 默认关；开启后未签名提交显示 Unverified，作者≠提交者时 Partially verified）。**验证在 push 时记录且持久化**：之后 key 轮换/撤销，已 Verified 的历史不变。
- **Verified 三条件**：(1) 签名可验证（公钥已上传 GitHub 账号）；(2) 提交/签名邮箱与账号已验证邮箱匹配（GPG 还需与 key UID 邮箱一致）；(3) 签名格式标准。S/MIME 无需上传公钥（信任链校验）。
- **Git 配置键**：`gpg.format`（openpgp/ssh/x509）、`user.signingkey`、`commit.gpgsign`、`tag.gpgsign`、`gpg.program`、`gpg.ssh.program`、`gpg.ssh.allowedSignersFile`；SSH 签名需 Git ≥ 2.34 + OpenSSH ≥ 8.1（8.7 有 bug）；本地校验 SSH 需 allowed_signers 文件（`<email> namespaces="git" <pubkey>`）；`git log --show-signature` / `%G?`（G/B/U/X/Y/R/E/N）。
- **GitHub REST API**：`POST /user/gpg_keys`（`armored_public_key`，scope `write:gpg_key`）、`GET/DELETE /user/gpg_keys`；`POST /user/ssh_signing_keys`（`key`/`title`，scope `write:ssh_signing_key`）、`GET/DELETE /user/ssh_signing_keys`；提交详情 `commit.verification`（`verified` / `reason` / `verified_at`）。
- **竞品**：GitKraken Preferences → Commit Signing（GPG key 下拉 + Generate new GPG Key + GPG Program 路径 + Sign commits/tags by default + Copy GPG Public Key）；Tower 支持 GPG 与 SSH（per-repo 覆盖、1Password SSH Agent、签名状态与 key 与 committer 邮箱不匹配警告）；Fork 支持 GPG signing。

#### Bosk 方案（定案）

- **格式裁定**：**GPG（OpenPGP）为主，SSH 签名同级可选（GitHub 支持且更简单，Git ≥ 2.34）**；S/MIME 不在本期；未开启时不改变用户 git 配置。
- **设置（Preferences → Commit Signing，接 #63）**：
  - 格式：off / openpgp / ssh；全局默认 + 仓库级覆盖（git config local）。
  - 开关：Sign commits by default（`commit.gpgsign`）、Sign tags by default（`tag.gpgsign`）。
  - GPG：`gpg.program` 路径（自动探测 gpg / Gpg4win / Homebrew）；签名 key 下拉（解析 `gpg --list-secret-keys --keyid-format=long --with-colons`：key id / UID / email / 过期）；可选「Generate new GPG Key」（`gpg --batch --generate-key`，可选 passphrase）。
  - SSH：选择 `~/.ssh/*.pub` 或 ssh-agent 中的 key；`gpg.ssh.program`；allowed_signers 文件（自动生成 `<email> namespaces="git" <pubkey>` 条目并可维护）；检测 Git ≥ 2.34 / OpenSSH 版本。
  - 写入前展示将修改的 git config 键值；一律经 `git config` 子进程（参数数组，不拼 shell）。
- **提交 / 标签流程（接 #24 提交/Amend、#28 stash/tag）**：
  - 提交面板显示签名指示 + 单次覆盖（`-S` / `--no-gpg-sign`）；开启时提交带签名；`-F` 传参保持钩子语义。
  - 签名失败（gpg 缺失 / pinentry 取消 / key 过期 / 未设 signingkey）→ 清晰错误（不自动降级为未签名）。
  - pinentry/passphrase 由 gpg-agent / ssh-agent 处理；子进程超时与可取消；应用**绝不存私钥/passphrase**。
- **本地验证**：`git verify-commit` / `%G?` 解析 → 提交列表/详情显示签名徽标（Good / Bad / Unknown / Unsigned）+ signer / key id / fingerprint；SSH 验证依赖 allowed_signers 配置（缺失时提示）。
- **GitHub 对接（接 #65 API 客户端）**：
  - 设置页「Upload to GitHub」：GPG 公钥（ASCII-armored）→ `POST /user/gpg_keys`；SSH 公钥 → `POST /user/ssh_signing_keys`；列表比对（按 fingerprint/key id）；可删除。
  - 提交列表/详情：有 GitHub 远端时调 commit verification API 显示 **Verified / Unverified / 原因**（如 unverified_email / no_user / unknown_key / bad_email）。
  - 诊断提示：Verified = 签名有效 + 公钥已上传 + 提交邮箱属于账号已验证邮箱；**只信本地 git 验证 + GitHub API 返回，绝不伪造 Verified**。
- **安全**：只存公钥/配置；不存 passphrase/私钥；不落日志；修改用户 git config 必须用户显式操作；`--no-verify` 红线不变。

#### 验收标准

- [ ] 设置里配好 GPG key → 提交产生 signed commit（`git log --show-signature` Good signature）→ 上传公钥后 GitHub `verification.verified=true`
- [ ] SSH 签名路径同样可用（Git ≥ 2.34）；allowed_signers 生成后本地验证 Good
- [ ] 未上传公钥 / 邮箱不匹配 → 显示 Unverified + 原因诊断
- [ ] 仓库级覆盖、单次 `-S` / `--no-gpg-sign` 生效
- [ ] 单测：gpg colons 输出解析、git config 读写、`%G?` 解析、API mock；无密钥泄漏

#### 调研来源（2027-01-01）

- [关于印发提交签名验证（GitHub Docs）](https://docs.github.com/zh/authentication/managing-commit-signature-verification/about-commit-signature-verification)；[REST API users (GPG keys / SSH signing keys)](https://docs.github.com/en/rest/users)；[Creating a GPG key](https://docs.github.com/en/rest/users/gpg-keys#create-a-gpg-key-for-the-authenticated-user)；[Creating an SSH signing key](https://docs.github.com/en/enterprise-server@3.23/rest/users/ssh-signing-keys)；[GitKraken Commit Signing](https://support.gitkraken.com/git-workflows-and-extensions/commit-signing-with-gpg/)；[Tower Commit & Tag Signing](https://www.git-tower.com/help/guides/integration/commit-tag-signing/mac)。

### 10.16 多身份与仓库级配置（Profiles / 每仓库 SSH key）（需求⑭，2027-01-01 追加，v1.0）

> 调研来源：Git `git-config` Conditional Includes（`gitdir`/`gitdir/i`/`worktree`/`hasconfig:remote.*.url`）、每仓库 `core.sshCommand` 与 `GIT_SSH_COMMAND`、`~/.ssh/config` Host 别名 + `IdentitiesOnly`、GitKraken Profiles、Fork 仓库级设置、Tower/Tower Profiles、SmartGit named accounts（来源见本节末）。

#### 事实与痛点（已核实）

- **Git 原生手段**：仓库级 `git config --local user.name/user.email`；全局 `includeIf` 条件包含（`gitdir:`/`gitdir/i:`、`worktree:`、`hasconfig:remote.*.url:`（Git 2.36+）、`onbranch:`）；`core.sshCommand` 按仓指定 ssh；`GIT_SSH_COMMAND` 环境变量；`~/.ssh/config` Host 别名 + remote URL 别名（`git@github-work:org/repo.git`）；`credential.useHttpPath` 区分 HTTPS 路径。
- **关键细节**：`IdentitiesOnly yes`（或 `-o IdentitiesOnly=yes`）必需——否则 ssh-agent 先试的钥匙可能登录为另一个账号；GPG/SSH 签名密钥与提交邮箱不匹配会导致 Verified 失败（接 §10.15）。
- **竞品**：GitKraken Profiles（身份/集成/标签按 profile 切换，每 profile 1 个 host 账号）；Fork 有仓库级 Settings for This Repository（身份覆盖），但未提供每仓 SSH key 选择（官方建议用 `~/.ssh/config`）；Tower 有 User Profiles + SSH key 关联；SmartGit 有 named accounts。

#### Bosk 方案（定案）

- **IdentityProfile 模型**：`name`（显示名）、`user.name` / `user.email`、`signing`（GPG/SSH 签名配置，接 #69）、`ssh_key`（私钥路径或 agent 标识，可空 = 跟随系统 ssh config/agent）、`host_account`（GitHub/GitLab 账号，接 #65）、`credential_account`（HTTPS 凭据）。
- **绑定与优先级（高 → 低）**：① **仓库显式绑定**（仓库设置 → Identity，存 `.git/bosk-settings.json`）；② **目录规则**（glob，如 `~/work/**` → work）；③ **remote URL 规则**（匹配 `hasconfig:remote.*.url:` 语义，如 `git@github.com:work-org/**`）；④ 默认 profile。UI 展示「生效身份 + 来源」。
- **应用方式**：
  - app 内部 git 子进程：通过 `-c user.name=... -c user.email=... -c core.sshCommand=...` 或 `GIT_SSH_COMMAND` 等环境变量注入——只影响本 app，不动用户配置。
  - 可选「同步到 git config」（显式开关）：把绑定写成 git 原生 `includeIf` 块（生成 `~/.config/bosk/identities/<profile>.gitconfig` 并在 `~/.gitconfig` 加 `[includeIf "gitdir:..."] path = ...`）或 repo-local `git config --local`；写前展示将修改的键值，可撤销；**绝不静默修改用户全局配置**。
- **每仓库 SSH key**：profile 指定 key 时生成 `core.sshCommand = ssh -i <key> -o IdentitiesOnly=yes`（或 `GIT_SSH_COMMAND`）；未指定则尊重 `~/.ssh/config` 与 agent；检测 key 权限（600/700）、缺失 key、host key 校验；`ssh -G <host>` 展示实际生效配置；HTTPS 凭据按 profile 选账号（`credential.useHttpPath` / 凭据助手 §6.2）。
- **UI**：Preferences → Identities（profile 管理，接 #63）；仓库设置 → Identity（生效身份 / 绑定覆盖 / 来源）；窗口标签/状态栏显示当前 identity；新克隆或打开仓库时按目录与 remote 规则自动套用并提示。
- **安全**：不存私钥/passphrase（只存 key 路径，私钥/口令留 ssh-agent）；settings JSON 不含 key 内容；改 global gitconfig 必须用户显式确认。
- **验收**：双 profile（work / personal）；`~/work/**` 下新仓提交身份与 push 使用的 SSH key 为 work，personal 仓不受影响；显式仓库绑定可覆盖目录规则；remote URL 规则对任意路径克隆的仓生效；`git config --show-origin` 与 app 显示一致；未开启同步时不改变终端行为。

#### 调研来源（2027-01-01）

- [git-config Conditional Includes](https://git-scm.com/docs/git-config#_conditional_includes)；[Core.sshCommand / IdentitiesOnly 实践](https://github.com/The-DevOps-Daily/devops-daily/blob/9104dd1abdd130ee23ff56328a0a32e20a325809/content/posts/specify-private-ssh-key-for-git-commands.md)；[GitKraken Desktop Preferences（Profiles）](https://support.gitkraken.com/gitkraken-desktop/preferences/)；[Fork Tracker #250 Let people select SSH key](https://github.com/fork-dev/Tracker/issues/250)；[Tower Commit & Tag Signing](https://www.git-tower.com/help/guides/integration/commit-tag-signing/mac)；[Accounts and integrations across Git clients](https://www.git-skills.dev/git-clients/general/integrations/)。

## 附录：核实来源索引（2027-01-01 实际读取）

- **GPUI 官方独立仓**：https://github.com/zed-industries/gpui （README：支持平台、pre-1.0、stable Rust、`[patch.crates-io]` 段；LICENSE-APACHE；crates.io `gpui` latest = 0.3.0）；文档站 https://gpui.rs
- **GPUI 拆仓背景报道**：Zed 官方博文 *"GPUI Has Its Own Repository"*（2026-12-09，拆仓原因、Delta 依赖、WASM 与 merge 权限说明），转引核实自 https://theterminal.space/software/gpui-standalone-repo-0-3-0-zed-delta 及 Zed 相关公开报道；Delta 产品信息参考 https://delta.dev 与 https://apiboo.com/blog/delta-vs-zed
- **GPUI Kit**：https://github.com/longbridge/gpui-kit （README：75+ 组件、Data Table、变高虚拟 List、编辑器、Dock；workspace `Cargo.toml`：`gpui = "=0.3.0"`、可选 `gpui-fast`、`ropey`、`syntect`、`tree-sitter`；源码 `crates/component/src/diff/mod.rs`：Readonly 虚拟化 Diff API）；可选加速分叉 https://github.com/longbridge/gpui-fast
- **GPUI-CE**：https://github.com/gpui-ce/gpui-ce （README、FAQ、AI Policy 说明、`uniform_list`）
- **CPUI**：https://github.com/DEEIX-AI/cpui 与 https://cpui.io/zh-cn/ （读取了 dev 分支 `README.zh-CN.md`、`docs/zh-CN/design.md`、`performance.md`、`roadmap.md`、`widgets.md`、`versioning.md`、`CHANGELOG.md`、GitHub API 仓库与 release 元数据）
- **MyGo**：https://github.com/egoist/mygo 与 https://mygo.run/llms.txt （读取了 `docs/ui.md`、`docs/ui/performance.md`、`docs/ui/code-editor.md`、`docs/ui/diff-viewer.md`、`docs/ui/list.md`、`docs/architecture.md`、`docs/native-modules.md`、README 与 GitHub release `v1.0.0-beta.20`）
- **NSH**：https://github.com/longbridge/nsh 与 https://nsh.dev/llms.txt （读取了 `LICENSE-APACHE`、workspace `Cargo.toml` 中 `license = "Apache-2.0"`、`imara-diff` 与 `syntect`/`rquickjs` 依赖注释、`README.md`、`docs/performance.md`、`docs/performance-report.md`、`docs/platforms` 及各平台页索引、`docs/rust.md`、`docs/compatibility.md`、`elements/diff-view.md`、`elements/editor.md`、`elements/terminal.md`）
- **跨框架 GUI Bench**：https://huacnlee.github.io/gui-bench/ （读取了页面数据 `data.json`，run id `2026-12-31-linux-x64` 与历史轮次 `carried` 记录，含原始指标数组与 `noisy` 标记）
- **NSGo（第五候选）**：https://github.com/nsgo-dev/nsgo 与 https://nsgo.dev/llms.txt （读取了仓库元数据与 release `v0.8.0`、`cmd/nsgo/registry.yaml`、`docs/comparison.md`、`docs/lists.md`、`docs/copying-components.md`、LICENSE 原文、`base/` 目录清单，以及 `base/diff/model.go`、`base/diff/patch.go`、`base/diff/review.go`、`base/commitgraph/graph.go`、`base/commitgraph/layout.go`、`base/commitgraph/history.go`、`base/dock/dock.go`、`base/datatable/datatable.go` 源码文档注释，`base/commitgraph/layout.go` 与 `bench_test.go` 全文、README（Go 1.27.5+ 出处）；GitHub issues 检索 Finger.Hold 为 0 结果）
- **Git 底层 crate**：`git2` crates.io API 最新 `0.22.0`（2026-12-20 更新）；`gix`（纯 Rust gitoxide 生态，具体最新小版本在 Phase 0 建 workspace 时由 crates.io 解析并锁定）
