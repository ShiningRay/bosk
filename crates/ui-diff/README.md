# ui-diff — Bosk Phase 0 Diff 视图切片（独立 bin）

GPUI Kit `Diff` 组件（gpui-kit 1.2.0，只读虚拟化 Diff）的二次封装验证切片：
加载 2,000 / 50,000 行 patch（含中文注释、长行、CJK 混排），验证
Split/Unified 切换、折叠展开、滚动与「行选区 → `git apply --cached`」
最小暂存链路（docs/plan.md §7 Day 3–5 切片 2/3）。不改 crates/app。

## 构建

```sh
cargo build --release -p ui-diff
# 产物: target/release/ui-diff.exe（或 cargo 共享目标目录下）
```

## 用法

```sh
ui-diff --sample 2k|50k [--seed N] [--patch-file P] [--repo DIR]
        [--mode split|unified] [--auto-stage A-B] [--auto-bench]
        [--measure-ms N] [--quit-after-ms N] [--log P]
```

| 参数 | 说明 |
| --- | --- |
| `--sample 2k` / `50k` | 程序化生成对应规模的合成 patch（默认 2k；同 seed 可复现，不向仓库塞静态大文件）。样本含中文注释、0.5–3 KB 长行、CJK 混排。 |
| `--patch-file P` | 加载真实 patch 文件（例如由 `git -C <仓库> diff` 生成的夹具样本）。 |
| `--repo DIR` | 暂存演示仓库。不给 `--patch-file` 时，视图直接加载该仓库的工作区 `git diff`（patch 与 index 严格对应）。只改 index，不碰工作区。 |
| `--mode split\|unified` | 初始模式（默认 unified）。 |
| `--auto-stage A-B` | 2.5 s 后自动把选区设为首个文件新侧第 A..=B 行，并走与「暂存选区」按钮完全相同的处理路径（真机端到端自动化入口）。需 `--repo`。 |
| `--auto-bench` | 自动基准序列：2 s 后帧测量 `--measure-ms` 毫秒 → 切 Split → 再测 → 切回 Unified → 滚动到末尾变更 → 汇总写日志。测量时会打开 GPUI 内置帧叠加。 |
| `--measure-ms N` | 连续重绘帧测量的时长（默认 5000）。 |
| `--quit-after-ms N` | N ms 后自动退出（供脚本采集 RSS / 自动化）。 |
| `--log P` | 会话日志路径（默认 `%TEMP%\bosk-ui-diff\session-<pid>.log`）。 |

## 界面与交互

- **Split/Unified 切换**：工具栏按钮；每次切换在日志记录「点击 → 新模式首帧」的耗时。
- **折叠/展开**：hunk 之间未变更上下文默认折叠为「Unchanged lines N」行，行上内置
  ↑ / ↓ / 全部展开按钮；工具栏另有全局「展开上下文 / 折叠上下文」。
- **滚动**：滚轮 / 滚动条 / 键盘（↑↓/PageUp/PageDown/Home/End）均可；
  变更间跳转按钮用 `next_change` / `previous_change` / `scroll_to_line`。
- **行选区暂存**（`--repo` 时）：在 diff 上拖行号选行 → 点「暂存选区 → git apply --cached」，
  经 diff-core 构造最小 patch 从 stdin 喂 `git apply --cached`，然后用真实
  `git diff --cached` 比对变更行是否与选区逐字一致；「取消暂存」走
  `--reverse --cached`；「刷新 diff」重读仓库未暂存变更。全过程
  （选区、构造出的 patch、git diff --cached 原文、比对结论）写入日志。

## 性能测量方法（对应报告口径，如实记录）

| 指标 | 方法 |
| --- | --- |
| 首屏时间 | 进程内 `DiffDemo::started`（窗口构建前）到第一次 `render()` 的耗时，写入日志 `first-paint`。 |
| 切换耗时 | `set_mode` 调用时刻 → `window.on_next_frame` 回调（新模式首帧渲染后）的耗时，日志 `switch`。 |
| 帧耗时 / FPS | 「帧测量」：`on_next_frame` 链式连续重绘整窗 N ms，帧完成时刻入环，统计帧数、平均/帧、p95、折算 FPS（日志 `measure-result`）。这是含 Diff 虚拟列表的整窗最重路径。 |
| 滚动帧节奏 | `DiffEvent::Scrolled`（每次滚轮滚动批次触发）的时间戳，最近 10 s 的间隔中位数折算 FPS（状态栏「滚动事件」；滚轮批次与帧不完全 1:1，属保守估计）。GPUI 内置帧叠加（`profiler` feature）提供渲染线程自己的帧耗时统计，截图留档。 |
| RSS | 外部采样：PowerShell 以 250 ms 周期读 `Get-Process -Id <pid>).WorkingSet64`，记录空闲与滚动/测量期间的峰值（进程不自行测量）。 |

## 与 diff-core 的关系

- patch 解析：视图侧用 gpui-kit 的 `DiffFile::parse`；暂存侧用 diff-core 的
  `parse_patch`。两者解析同一 patch 文本，行号语义一致（1-based 源行号）。
- 选区映射：`gpui_kit::component::diff::DiffLineRange`（`side + start..=end`，
  跨 side 表示 patch 顺序范围）→ diff-core `selection_for_line_marks`。
- 暂存：`build_staging_patch` → `stage_selection`（stdin → `git apply --cached`，
  参数数组，`core.autocrlf=false`）。
