# perf-gate — Bosk §6.4 性能门禁

对应 `docs/plan.md` §6.4 性能预算与 §7 Phase 3「性能门禁 CI 通过」，GitHub issue **#43**。
本 crate 以**真实执行**各内置 bench 模式（子进程 argv 数组，无 shell 拼接）采集数据，
按可配置阈值判定，输出 Markdown/文本对照表 + JSON 报告；未达标默认退出码 `1`，可
`--warn-only`。

- 零新增第三方依赖：仅 `std` + 同仓 path 依赖 `watcher`（50k 脏区合并刷新压测）；
  `Cargo.lock` 仅加入 `perf-gate` 自身条目。
- 不修改 `crates/ui-workbench`（#50 进行中）、不改其它 crate / 根 `Cargo.toml` / `docs/`。

## 构建与测试

```sh
cargo fmt -p perf-gate -- --check
cargo clippy -p perf-gate --all-targets -- -D warnings
cargo test -p perf-gate
cargo build --release -p perf-gate
# GUI 实测还需（性能门禁会调用它们的 bench 模式）：
cargo build --release -p ui-workbench -p ui-graph
```

## 用法

```sh
# 默认：读取内置 budget.toml 阈值，自动找 repo-1m/dirty-50k 与同目录/target 下的 bench 二进制
perf-gate --fixtures C:\Users\ShiningRay\bench-fixtures

# 指定报告输出目录（默认 target/perf-gate；写 perf-report.md 与 perf-report.json）
perf-gate --fixtures /path/to/bench-fixtures --report-dir perf-report

# CI/快速冒烟：生成小型真实 git 夹具 repo-small / dirty-small，warn-only（不阻断）
perf-gate --fixtures target/perf-fixtures --generate-small --ci --cold-runs 3 --report-dir perf-report

# 单 suite / 覆盖阈值 / 完整 10 分钟静置 RSS
perf-gate --suites graph,diff
perf-gate --limit graph_first_paint_ms=350 --set cold_runs=5
perf-gate --set soak_seconds=600
```

退出码：`0` 全部达标/跳过/warn-only；`1` 存在未达标项（严格模式）；`2` 参数、配置或
夹具生成等运行错误。缺失夹具/二进制时对应指标行标为「跳过」并在说明里给出生成/构建
命令（**不会自动长时间生成** `repo-1m` / `dirty-50k`）。

### 夹具

- 默认夹具根目录：`$BOSK_PERF_FIXTURES` / `$BOSK_BENCH_FIXTURES`，否则 Windows 上为
  `C:\Users\ShiningRay\bench-fixtures`，其他平台为 `$HOME/bench-fixtures`。
- 必需夹具：`<fixtures>/repo-1m`（100 万提交，§6.4 首屏/滚动/冷启动）与
  `<fixtures>/dirty-50k`（50k 文件脏工作区，status / watcher）。可用 `--repo-1m` /
  `--dirty-50k` 单独覆盖。
- 缺失时的生成命令（与 `tools/bench-gen/README.md` 一致，需手动执行）：

  ```sh
  cargo build --release --manifest-path tools/bench-gen/Cargo.toml
  tools/bench-gen/target/release/bench-gen gen-repo --commits 1000000 \
    --out C:\Users\ShiningRay\bench-fixtures\repo-1m --branches 8 --checkpoint-every 50000
  tools/bench-gen/target/release/bench-gen gen-dirty --files 50000 \
    --out C:\Users\ShiningRay\bench-fixtures\dirty-50k
  ```

- `--generate-small`：用 `git fast-import` 生成真实线性提交的 `repo-small`（默认
  2,000 commits）与 `dirty-small`（默认 2,000 文件：95% tracked / 10% modified /
  5% untracked），供 CI 快速冒烟。它**不等价**于 1M/50k 全量预算验证，报告说明里会
  明确标注。

## 采集的指标与 §6.4 对应

| §6.4 场景 | 指标键 | 目标（默认，见 `budget.toml`） | 采集方式 |
| --- | --- | --- | --- |
| 冷启动到主窗口可交互（热缓存，10 次中位数） | `cold_start_ms`（平台阈值 `cold_start_ms_windows/macos/linux`） | mac ≤250 / win ≤450 / linux ≤400 ms | `ui-workbench --bench --repo <repo-1m> --count 100000` 新进程运行 `cold_runs` 次（默认 10），取 `BENCH first_paint_ms` 中位数 |
| 打开 10 万提交仓库首屏 Commit Graph 可见 | `graph_first_paint_ms` | ≤300 ms | 同上；同时记录 `BENCH first_paint_ms` 中位数 |
| 历史列表 / 文件树滚动 | `graph_scroll_fps`、`graph_scroll_p99_ms` | ≥110 FPS、p99 ≤16 ms | `BENCH scroll_fps_median_est` / `scroll_frame_p99_ms`（10 次中位数） |
| 切换普通 commit（diff ≤2,000 行） | `commit_switch_ms`、`commit_switch_cached_ms` | ≤80 ms；命中缓存 ≤16 ms | `ui-workbench --diff-bench` 的 `small_select_to_first_frame_ms` / `cached_select_to_first_frame_ms`（点击到 Diff 上屏第一帧） |
| 打开大 Diff（50,000 行变更） | `large_diff_skeleton_ms`、`large_diff_scroll_p99_ms`、`large_diff_scroll_fps` | 骨架 ≤150 ms；滚动 p99 ≤16 ms、≥110 FPS | `ui-workbench --diff-bench` 的 `large_skeleton_first_frame_ms`（报告值取最后一次出现）、`scroll_frame_p99_ms`、`scroll_fps_median_est` |
| 工作区 50,000 文件 status 合并刷新 | `status_load_ms`、`status_scroll_fps`、`status_scroll_p99_ms`、`watcher_min_refresh_gap_ms`、`watcher_batches_per_sec_max` | 加载 ≤3000 ms（工程默认目标）；滚动 ≥110 FPS、p99 ≤16 ms；合并刷新最小间隔 ≥500 ms；批频率 ≤2 批/秒 | `ui-workbench --status-bench --repo <dirty-50k>` 的 `STATUSBENCH load_ms`/`scroll_*`；`watcher::RepoWatcher` 对 `dirty-50k` 连续写入 `watcher_write_seconds`（默认 6s，同 `crates/watcher/tests/stress.rs` 口径）测批间隔与批频率 |
| 长驻内存（工作集 ≤300–500 MB；静置 10 分钟稳定） | `rss_peak_mb`、`soak_rss_max_mb`、`soak_rss_growth_mb` | 峰值 ≤500 MB；静置增长 ≤50 MB（工程默认目标） | 外部/系统 API 采样子进程 RSS：Windows `K32GetProcessMemoryInfo`、Linux `/proc/<pid>/status VmRSS`、macOS `proc_pidinfo(PROC_PIDTASKINFO)`（失败回退 `ps`）；`--soak-seconds 600` 时额外启动 `ui-workbench` 正常模式静置采样 |
| ui-graph 独立切片 | `uigraph_first_paint_ms`、`uigraph_scroll_fps`、`uigraph_scroll_p99_ms`、`uigraph_verify` | 与 workbench 同口径；verify=1 表示 `VERIFY` 全绿 | `ui-graph <repo-1m> --count 100000 --bench --verify` |

信息行（无硬阈值，写入表格与 JSON）：graph 的 `load_ms` / `first_batch_ms` / 跳转延迟，
diff 的 applied/load/parse 耗时，status 的 `scan_ms` / `entries`，ui-graph 的
`load_ms` / `first_batch_ms`，watcher 的单批路径数 / 截断批数等。

## 阈值配置与覆盖

默认预算在 `crates/perf-gate/budget.toml`（编译时通过 `include_str!` 内置，运行时无需
查找该文件）。`--config <file>` 可叠加覆盖其中任意键；未知段/键直接报错，避免拼写错误
静默失效。覆盖优先级：默认 < `--config` < 环境变量 < `--set` / `--limit` <
`--cold-runs` / `--soak-seconds`。

- 通用键环境变量：`BOSK_PERF_<KEY_UPPER>`，如 `BOSK_PERF_COLD_RUNS=3`。
- 阈值键环境变量：`BOSK_PERF_LIMIT_<KEY_UPPER>`，如
  `BOSK_PERF_LIMIT_GRAPH_FIRST_PAINT_MS=400`。
- 方向：键名含 `_min` 的为下限（实测 ≥ 阈值），其余为上限（实测 ≤ 阈值）。
- 放宽：`--relax <FACTOR>` 或 `--ci`（用 `ci_relax_multiplier`，默认 1.5）：上限 ×
  FACTOR、下限 ÷ FACTOR；报告目标列会同时标出基准阈值。内联检查（如 bench 成功次数）
  不放宽。
- `--warn-only`：未达标 / 运行失败记「警告」，退出码 0；`--ci` = `--warn-only` +
  放宽。报告策略与 JSON `policy` 字段会写明。

## CI 策略（`.github/workflows/perf-gate.yml`）

- 独立 workflow 文件，**不改 `ci.yml`**；触发：`workflow_dispatch`（可选输入
  `fixtures_mode=small|full|skip`、`soak_seconds`、`strict`）+ 每周一 `schedule`。
- 三平台矩阵（ubuntu/windows/macos）：先跑 `fmt`/`clippy`/`test -p perf-gate` 与
  release 构建 `perf-gate` + `ui-workbench` + `ui-graph`，再跑门禁。
- 默认 `small`：runner 上没有 `repo-1m` 时用 `--generate-small` 生成小型合成夹具
  （`repo-small`/`dirty-small`）并把 `--cold-runs` 降到 3；`full` 模式尝试使用 runner
  上的完整夹具，缺失则跳过重型项并明确标注；`skip` 模式仅产出全部跳过的报告。
- 默认 `--ci`（warn-only + 1.5× 放宽）：GitHub 共享 runner 的头动/噪声大，避免误报
  阻断；`strict=true` 可手动切严格模式。报告 artifact 三平台分别上传，并写入
  `$GITHUB_STEP_SUMMARY`。
- Linux headless runner 使用 `xvfb-run -a` + Mesa 软件渲染尝试启动 GPUI；若仍无法
  启动，GUI 行记为「未采集/警告」而不是把 CI 变红（策略体现在报告的 `policy` 与
  说明中）。

## 已知边界与未验证项

- **冷启动锚点**：`cold_start_ms` 使用内置 `first_paint_ms`（`RepoSession` 创建→首帧
  提交行上屏），不包含操作系统加载器/进程创建前时间（不改 `ui-workbench` 边界）。
  每次均为全新进程，10 次取中位数；报告说明会标注该口径。
- **60Hz vsync 与 §6.4 滚动目标**：§6.4 的「≥110 FPS / p99 <16 ms」对应 120Hz 屏；
  在 60Hz vsync 屏上帧间隔天然约 16.67 ms，滚动 FPS 约 60、p99 略高于 16 ms、
  缓存命中首帧约 16.7 ms 属显示器节拍限制。默认阈值仍严格按 §6.4 不放松；60Hz
  环境可用 `--set scroll_fps_min=60 --set scroll_p99_ms=17.5` 等显式覆盖后复测，
  并在报告中保留原始实测值。
- **bench 进程收尾**：`ui-graph` 报告后不会自动关窗，`ui-workbench` 在报告后 hold
  2.5s/8s 供外部采样；runner 在收到 `done` 标记后宽限 0.5–1.0s 即结束子进程（表/JSON
  记录 `killed_after_done`），不影响报告与 RSS 峰值采集。
- **静置 10 分钟 RSS**：默认 `soak_seconds=0` 跳过；完整 §6.4 需 `--soak-seconds 600`
  （手动或 workflow 输入），未跑时表格明确标「跳过」。
- **CI 小夹具**：`--generate-small` 是冒烟规模，**未验证** 1M/50k 全量阈值；全量预算
  仍需在开发机/有完整夹具的 runner 上执行 `full` 模式。
- **watcher 压测**：直接改写 `dirty-50k` 的工作区文件（与 `crates/watcher/tests/stress.rs`
  相同做法）；只读夹具请复制后再跑或跳过 `watcher` suite。
- **全量耗时**：`repo-1m` + 10 次冷启动 + diff/status/watcher + ui-graph（无 200 帧
  上限，10 万行滚动约 4 分钟）全量跑约 4–6 分钟；CI `small` 模式只需数十秒到 2 分钟。
- **跨平台 GUI**：三平台 bench 实测依赖 runner 有可用的显示/GPU 环境；Linux headless
  下 `xvfb` + 软件渲染是否成功以实际 CI 结果为准。
