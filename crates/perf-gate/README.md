# perf-gate — Bosk §6.4 性能门禁

对应 `docs/plan.md` §6.4 性能预算与 §7 Phase 3「性能门禁 CI 通过」，GitHub issue **#43**；
RSS / 120Hz / 静置 10 分钟跟进见 issue **#129**。
本 crate 以**真实执行**各内置 bench 模式（子进程 argv 数组，无 shell 拼接）采集数据，
按可配置阈值判定，输出 Markdown/文本对照表 + JSON 报告；未达标默认退出码 `1`，可
`--warn-only`。

- 零新增第三方依赖：仅 `std` + 同仓 path 依赖 `watcher`（50k 脏区合并刷新压测）；
  `Cargo.lock` 仅含 `perf-gate` 自身条目。
- 不修改 `crates/ui-workbench`（wingtr #117 进行中）、不改其它 crate / 根 `Cargo.toml` / `docs/`。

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

# 单 suite / 覆盖阈值 / 完整 10 分钟静置 RSS（含全部 bench 一起出一份报告）
perf-gate --suites graph,diff
perf-gate --limit graph_first_paint_ms=350 --set cold_runs=5
perf-gate --soak-seconds 600
perf-gate --idle-sample 600 --report-dir target/perf-gate-with-10m-soak

# 只跑 10 分钟静置 RSS（不跑其它 bench；额外产出逐点 CSV）
perf-gate --suites soak --idle-sample 600 --report-dir target/perf-soak-10m

# 刷新率相关（Windows 默认自动检测主显示器；其它平台未自动检测时保持 §6.4 120Hz 严格阈值）
perf-gate --refresh-hz 60        # 显式指定刷新率（也可 --set refresh_hz=60）
perf-gate --set refresh_adaptive=false   # 关闭 vsync 等价口径，强制按 limits 原值（110fps/16ms）判定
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

| §6.4 场景 | 指标键 | 目标（默认基准，见 `budget.toml`） | 采集方式 |
| --- | --- | --- | --- |
| 冷启动到主窗口可交互（热缓存，10 次中位数） | `cold_start_ms`（平台阈值 `cold_start_ms_windows/macos/linux`） | mac ≤250 / win ≤450 / linux ≤400 ms | `ui-workbench --bench --repo <repo-1m> --count 100000` 新进程运行 `cold_runs` 次（默认 10），取 `BENCH first_paint_ms` 中位数 |
| 打开 10 万提交仓库首屏 Commit Graph 可见 | `graph_first_paint_ms` | ≤300 ms | 同上；同时记录 `BENCH first_paint_ms` 中位数 |
| 历史列表 / 文件树滚动 | `graph_scroll_fps`、`graph_scroll_p99_ms` | 基准 ≥110 FPS、p99 ≤16 ms（120Hz 及以上屏）；刷新率已知且 <120Hz 时按下方「vsync 等价口径」自动换算 | `BENCH scroll_fps_median_est` / `scroll_frame_p99_ms`（10 次中位数） |
| 切换普通 commit（diff ≤2,000 行） | `commit_switch_ms`、`commit_switch_cached_ms` | ≤80 ms；命中缓存基准 ≤16 ms（120Hz 及以上）；低刷新率 vsync 屏按帧周期等价换算 | `ui-workbench --diff-bench` 的 `small_select_to_first_frame_ms` / `cached_select_to_first_frame_ms`（点击到 Diff 上屏第一帧） |
| 打开大 Diff（50,000 行变更） | `large_diff_skeleton_ms`、`large_diff_scroll_p99_ms`、`large_diff_scroll_fps` | 骨架 ≤150 ms；滚动基准 p99 ≤16 ms、≥110 FPS（vsync 屏同上换算） | `ui-workbench --diff-bench` 的 `large_skeleton_first_frame_ms`（报告值取最后一次出现）、`scroll_frame_p99_ms`、`scroll_fps_median_est` |
| 工作区 50,000 文件 status 合并刷新 | `status_load_ms`、`status_scroll_fps`、`status_scroll_p99_ms`、`watcher_min_refresh_gap_ms`、`watcher_batches_per_sec_max` | 加载 ≤3000 ms（工程默认目标）；滚动基准 ≥110 FPS、p99 ≤16 ms（vsync 屏同上换算）；合并刷新最小间隔 ≥500 ms；批频率 ≤2 批/秒 | `ui-workbench --status-bench --repo <dirty-50k>` 的 `STATUSBENCH load_ms`/`scroll_*`；`watcher::RepoWatcher` 对 `dirty-50k` 连续写入 `watcher_write_seconds`（默认 6s）测批间隔与批频率 |
| 长驻内存（常规工作集 ≤300–500 MB，不含文件页缓存；静置 10 分钟稳定） | 硬门禁：`rss_peak_mb`（`rss_max_mb`）、`rss_private_peak_mb`（`rss_private_max_mb`）；静置：`soak_rss_max_mb`、`soak_rss_growth_mb` | 总 WorkingSet RSS 峰值 ≤500 MB（保留原口径）；私有内存峰值 ≤300 MB（取 300–500 MB 区间下沿）；静置总 RSS 峰值 ≤500 MB、端点增长 ≤50 MB | 每次采样一次系统调用取总 RSS 与私有内存：Windows `K32GetProcessMemoryInfo` 的 `WorkingSetSize` 与 `PagefileUsage`（=`PrivateUsage`），并取内核 `PeakPagefileUsage`（精确峰值私有提交字节）；Linux `/proc/<pid>/status` 的 `VmRSS`/`RssAnon`；macOS `proc_pidinfo` 的 `pti_resident_size`（无私有口径） |
| ui-graph 独立切片 | `uigraph_first_paint_ms`、`uigraph_scroll_fps`、`uigraph_scroll_p99_ms`、`uigraph_verify` | 与 workbench 同口径；verify=1 表示 `VERIFY` 全绿 | `ui-graph <repo-1m> --count 100000 --bench --verify` |

信息行（无硬阈值，写入表格与 JSON）：
- 各 suite 峰值 RSS 最大值（`graph_peak_rss_mb` / `diff_peak_rss_mb` / `status_peak_rss_mb` /
  `uigraph_peak_rss_mb`）与 `rss_peak_mb` 备注里的来源场景，用于直接定位峰值来自哪个 bench；
- bench 报告后低频工作集构成快照（不在测量帧期间运行，不影响帧耗时埋点）：Windows 用
  `VirtualQueryEx` + `K32QueryWorkingSetEx` 逐页统计并汇总 `rss_private_resident_max_mb`
  （私有常驻）与 `rss_file_mapped_snapshot_max_mb`（`MEM_MAPPED` 文件映射常驻页，含 pack/idx），
  Linux 用 `/proc/<pid>/smaps_rollup` 与 `RssFile`；每个子进程明细的 `peak_private_mb` 与
  快照构成也写入 Markdown 运行记录与 JSON `runs` 字段；
- graph 的 `load_ms` / `first_batch_ms` / 跳转延迟，diff 的 applied/load/parse 耗时，
  status 的 `scan_ms` / `entries`，ui-graph 的 `load_ms` / `first_batch_ms`，watcher 的单批
  路径数 / 截断批数，以及静置的 `soak_private_growth_mb` / `soak_rss_robust_growth_mb` 等。

## 阈值配置与覆盖

默认预算在 `crates/perf-gate/budget.toml`（编译时通过 `include_str!` 内置，运行时无需
查找该文件）。`--config <file>` 可叠加覆盖其中任意键；未知段/键直接报错，避免拼写错误
静默失效。覆盖优先级：默认 < `--config` < 环境变量 < `--set` / `--limit` <
`--cold-runs` / `--soak-seconds`（`--idle-sample` 同 `--soak-seconds`）/ `--refresh-hz`。

- 通用键环境变量：`BOSK_PERF_<KEY_UPPER>`，如 `BOSK_PERF_COLD_RUNS=3`、`BOSK_PERF_REFRESH_HZ=60`。
- 阈值键环境变量：`BOSK_PERF_LIMIT_<KEY_UPPER>`，如
  `BOSK_PERF_LIMIT_GRAPH_FIRST_PAINT_MS=400`、`BOSK_PERF_LIMIT_RSS_PRIVATE_MAX_MB=300`。
- 方向：键名含 `_min` 的为下限（实测 ≥ 阈值），其余为上限（实测 ≤ 阈值）。
- 放宽：`--relax <FACTOR>` 或 `--ci`（用 `ci_relax_multiplier`，默认 1.5）：上限 ×
  FACTOR、下限 ÷ FACTOR；报告目标列会同时标出基准阈值。内联检查（如 bench 成功次数）
  不放宽。`budget.toml` 的 vsync 等价口径在 `--relax`/`--ci` 之外单独计算（与刷新率有关，
  见下节），报告中会明确写出公式与原始基准值。

## 120Hz / 60Hz 滚动预算口径（issue #129）

`docs/plan.md` §6.4 原文（`docs/plan.md:301`）为：

> 120Hz 屏 ≥ 110 FPS（60Hz 屏满帧），帧耗时 p99 < 16ms，滚动过程 0 主线程 IO

也就是：`≥110 FPS` 与 `p99 <16 ms` 是 **120Hz 屏**判据，60Hz 屏的 FPS 判据是「满帧」（60 FPS）。
在 vsync 开启的 60Hz 屏上，帧间隔被量化在 ~16.67 ms 的整数倍（1 帧周期），因此 p99 不可能稳定
<16 ms；实测 59.9 FPS、p99 17.0–17.4 ms 属于显示器节拍 + 采样抖动，而非主线程慢（掉到半帧率
30 FPS 或漏帧到 2 帧周期 ~33.3 ms 才是真实掉帧）。同理，`cached_select_to_first_frame_ms`
的埋点是「点击→下一帧上屏」，实测 payload `applied` 仅 ~0.2–0.5 ms，而首帧 ~16.5 ms，差值来自
vsync 帧等待，因此缓存命中首帧也纳入同一帧周期下限。

**换算规则**（`[general]`，默认 `refresh_adaptive=true`）：

- 当刷新率 `R` 已知且 `R >= 120`（如 120Hz/144Hz 屏）：**完全使用 `budget.toml` 原阈值**
  （滚动 ≥110 FPS、p99 ≤16 ms、缓存首帧 ≤16 ms），不做任何放宽。
- 当刷新率 `R` 已知且 `R < 120`：
  - 滚动 p99 与缓存首帧上限：`max(配置基准, vsync_p99_slack_factor × 1000 / R)`，
    默认 `vsync_p99_slack_factor = 1.2`（限制在 `[1, 10]` 内，保证阈值不小于 1 个帧周期）。
    60Hz 下 `max(16, 20.0) = 20.0 ms`（59Hz 报告值下约 `20.34 ms`）；任何一次漏帧（2× 帧周期
    33.3 ms）都会让 p99 超过 20 ms 而失败。
  - 滚动 FPS 下限：`min(配置基准, vsync_fps_ratio × R)`，默认 `vsync_fps_ratio = 0.98`
    （限制在 `(0, 1]` 内）。60Hz 下为 `58.8 FPS`（59Hz 下为 `57.82 FPS`），允许 `p50=16.69ms`
    计算出的 `59.9 fps` 舍入，但掉到 30/40 FPS 立即失败。
- **刷新率来源与回退**：
  - 显式指定优先：`--refresh-hz <Hz>`、`--set refresh_hz=<Hz>` 或 `BOSK_PERF_REFRESH_HZ=<Hz>`。
  - `refresh_hz = 0`（默认）时，Windows 通过 `EnumDisplaySettingsW`（`ENUM_CURRENT_SETTINGS`）
    自动检测主显示器当前模式的 `dmDisplayFrequency`（整数 Hz）。注意部分 59.94Hz 面板驱动
    报告整数 `59`，帧周期按 `1000/59 ≈ 16.95 ms` 估算，偏差 <1.6%，公式系数已覆盖该误差。
  - **其它平台（Linux/macOS）当前未实现刷新率自动检测**：`refresh_hz=0` 且自动检测失败时，
    报告说明明确标 `refresh_hz 未知` 并**保持 `budget.toml` 严格基准（110 FPS / 16 ms）**，
    不会把未知环境静默当成 60Hz 放宽；需要低刷屏判据时由测试者显式传 `--refresh-hz 60`。
  - `--set refresh_adaptive=false` 可在任何平台一键关闭 vsync 换算、强制按 `limits` 原值判定。
- 报告呈现：调整过的行在「目标」列显示换算后的限值，并在括号内写出公式、原始基准与
  「§6.4 120Hz 基准不放宽」字样；JSON `configured_limit` 为换算后基准限值，`limit` 为叠加
  `--relax` 后的限值，`detail`/`notes` 均保留完整依据。

## RSS 峰值 522.6 MB 定位与内存口径（issue #129）

### 1. 定位结论（场景与构成）

对 PR #128 原报告 JSON 的逐 run 复核（同机同源码）：

- 522.6 MB 出现在 **`ui-workbench --bench --repo repo-1m --count 100000`**（第 7/10 次冷启动运行），
  不是 diff 或 status 场景；同次报告其余场景峰值为：`--diff-bench` **131.3 MB**、
  `--status-bench` **150.0 MB**、`ui-graph --bench --verify` **480.6 MB**。`--bench` 10 次峰值为
  479.9–522.6 MB（中位约 485 MB），说明 522.6 是围绕 ~485 MB 基线的向上波动。

逐页归因（`VirtualQueryEx` 找已提交区段 + `K32QueryWorkingSetEx` 统计 Valid/Shared 页并按
`MEM_PRIVATE`/`MEM_MAPPED`/`MEM_IMAGE` 分类，`GetMappedFileNameW` 区分 `.pack`/`.idx`，
校验合计与 `WorkingSetSize` 一致）实测结果：

| 场景（采样时刻） | 总 WorkingSet | 私有常驻 (MEM_PRIVATE) | 文件映射常驻 (MEM_MAPPED) | 其中 pack 文件 | 其中 idx 索引 | 镜像常驻 (MEM_IMAGE) | 私有提交 (PrivateUsage) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `ui-workbench --bench` count=1000 | 136.3 MB | 50.1 MB | 40.9 MB | 2.4 MB | 36.4 MB | 45.3 MB | 83.0 MB |
| `ui-workbench --bench` count=100000 | 450.9 MB（瞬时峰值可达 500+） | 113.0 MB | 292.6 MB | 233.9 MB | 56.6 MB | 45.3 MB | 151.5 MB |
| 同上，perf-gate 报告后快照（本次 10 次完整跑范围） | 各 run 结束总 RSS ~450 MB（瞬时峰值见下表） | 116.7–119.5 MB | 292.6–295.4 MB | — | — | 43.9–46.6 MB | 峰值 PrivateUsage 219.1–238.2 MB（内核峰值口径） |

同一窗口在 1000 → 100000 提交时，`MEM_PRIVATE` 常驻只增加 ~63 MB，而 `MEM_MAPPED` 文件映射
常驻增加 ~252 MB（pack 从 2.4 MB → 233.9 MB）。`repo-1m` 夹具由 bench-gen `--checkpoint-every 50000`
生成，含 **20 个 `.pack`（共 ~2.77 GB）与 20 个 `.idx`（共 ~392 MB）**；gix `stream_commits`
遍历 10 万提交时对对象随机定位/解压（`gix-odb` 使用 mmap 映射 pack 与索引），把文件页换入进程
工作集。另用一个独立生成的单 pack 10 万提交仓（pack 249.6 MB + idx 41.2 MB）做对照，
`--bench --count 100000` 峰值 WorkingSet 同样达 **456–479 MB**（其中私有常驻 ~146 MB、
共享工作集 ~310 MB），证明大工作集主要来自遍历过程中 mmap 文件页驻留，而非 20 个索引文件数量本身。

### 2. 数据结构与私有内存归因

- **工作集大头（~290 MB）**：`gix-odb` mmap 的 pack 数据页（~234 MB）与 `.idx` 索引页（~57 MB），
  加上 `MEM_IMAGE`（可执行文件与 DLL 共享镜像页）~45 MB。这些页是 clean file-backed 页缓存，
  与其它进程共享、内存压力下由 OS 立即回收，不是泄漏或堆驻留。`MEM_PRIVATE` 私有常驻在稳态只有
  ~116–118 MB（正常模式静置 15s 首尾快照：私有常驻 116.0 → 116.7 MB，而 `MEM_MAPPED` 稳定
  292.6 MB 不变；本次完整 10 次 `--bench` 结束快照私有常驻为 116.7–119.5 MB，10 分钟静置首尾为 113.8 → 104.5 MB）。
- **私有提交瞬时值（PrivateUsage 峰值 ~220–235 MB）高于稳态私有常驻（~118 MB）约一倍**，来源为
  加载 10 万行期间的分配/释放churn：
  - `CommitListModel::snapshot()`（`crates/viewmodels/src/commit_list.rs:199`）每次
    `Arc::from(state.rows.as_slice())` 全量拷贝窗口行结构体（10 万行约 13.6 MB/次），而
    `ui-workbench` 的 `spawn_notice_pump`（`commit_graph.rs:1753`）以 `PUMP_POLL_LOADING = 12ms`
    调 `shared.refresh` 触发快照，加载期产生数十次全窗口拷贝（累计分配/释放 ~0.8–1 GB）；
  - `gix_impl.rs` 的 `OBJECT_CACHE_BYTES = 32 MiB` 对象缓存、流式批缓冲、`GraphModel`
    （10 万行 `lanes`/`hash_to_row`）以及 `refresh_signature_badges` 的 10 万行签名 `HashMap`。

### 3. 报告口径调整与复议依据（未放宽原 RSS 上限）

- **不删除、不放宽原口径**：`rss_peak_mb` 仍以 `rss_max_mb = 500` 对**总 WorkingSet/VmRSS** 做严格硬门禁；
  只要总 RSS 超过 500 MB，严格模式报告就明确显示「未达标」（也验证了本门禁不会被静默改成全绿）。
  报告同时列出各场景峰值 RSS（`graph_peak_rss_mb` 等）与每个 run 的结束构成快照。
- **新增更严的私有工作集硬门禁**：`rss_private_max_mb = 300`（取 §6.4「常规工作集 ≤300–500 MB」
  区间**下沿 300 MB**，比 500 MB 更严），对应新行 `rss_private_peak_mb`：
  - Windows：一次 `K32GetProcessMemoryInfo` 读取 `PrivateUsage`（私有提交字节，≥ 私有常驻工作集的
    上界）并结合内核维护的 `PeakPagefileUsage`（精确峰值私有提交字节，不受 200 ms 采样间隔漏采影响）；
  - Linux：`RssAnon`（匿名常驻页，不含文件映射页）；
  - macOS：未实现私有口径，该行标「跳过」，原 `rss_peak_mb` 仍按 500 MB 严格判定。
- **复议结论与依据**：§6.4 原文明确写「常规工作集 ≤ 300–500 MB（**不含已缓存的文件内容大 buffer**）」。
  本 bench 超额部分主要来自 gix mmap 的 pack/idx 页缓存（`MEM_MAPPED`，~295 MB），属于 OS 文件缓存，
  恰好属于 §6.4 括号排除项。因此建议将 §6.4「常规工作集」的**判定主口径**定为私有内存
  `rss_private_peak_mb`（本 PR 已按 300 MB 下沿设硬门禁并实测 ~230 MB 达标），把总 WorkingSet
  `rss_peak_mb` 作为观测项保留。若项目坚持「总 WorkingSet 也 ≤500 MB」，则必须按下节优化项改
  引擎/UI 代码（非 `perf-gate` 口径能解决）。

### 4. 需要改代码的后续优化项（位置、代价、建议——本任务边界未改）

本任务边界只允许改 `crates/perf-gate/**`，且 wingtr 正在改 `crates/ui-workbench`（#117），以下优化
**未实施**，留给引擎/UI 负责人在对应 issue 处理：

1. **消除 mmap 文件页对 WorkingSet 的占用与页缓存压力**（位置：`crates/git-engine/src/gix_impl.rs`
   的 `GixEngine`/`stream_commits` 与 gix `open`/`odb` 配置；上层影响 `ui-workbench` 与 `ui-graph`）：
   - 代价：遍历 10 万提交把 ~295 MB pack/idx 文件页换入 WorkingSet，在内存紧张机器上会挤占 OS 页缓存，
     并使所有按 WorkingSet 统计的 RSS 工具显示 ~500 MB。
   - 建议：评估 gix pack 读取是否可配置为不带 mmap 的流式/缓冲读（`gix-odb` 的 pack 窗口/mmap 策略选项），
     或在 Unix 上对 pack 映射做 `madvise(MADV_RANDOM)` 避免顺序预读放大驻留；同时评估
     `OBJECT_CACHE_BYTES`（32 MB）在大窗口流式遍历时是否偏大。注意 Windows mmap 文件页由 OS 按页缓存
     回收，此项对 Windows 卡顿非直接根因，优先做测量口径拆分。
2. **减少流式加载期的全窗口快照拷贝与堆 churn**（位置：`crates/viewmodels/src/commit_list.rs:199-208`
   `CommitListModel::snapshot`；触发侧 `crates/ui-workbench/src/commit_graph.rs:1183` `PUMP_POLL_LOADING`
   与 `GraphShared::refresh`）：
   - 代价：10 万行 `CommitRow`（约 136 B/行）每次 `snapshot()` 整体复制 ~13.6 MB，加载期 12ms 轮询
     反复复制导致 ~1 GB 级瞬时分配释放与私有提交峰值 ~230 MB（稳态私有常驻仅 ~118 MB），并延长锁持有时间。
   - 建议：把 `CommitListSnapshot` 的 `Arc<[CommitRow]>` 改为分块不可变结构（例如 `Vec<Arc<[CommitRow]>>`
     固定块大小或 CoW 分块 Vec，快照只克隆块指针，`apply_batch` 仅追加新块），或增大加载期合并窗口
     （如 12ms → 50ms，加载期快照次数减少约 4×，对首屏 `first_paint_ms` 影响需实测，不能盲目放大）。
3. **压缩提交列表持久模型与签名表**（位置：`commit_graph.rs` `GraphModel` 的 `lanes: VecDeque<LaneRow>`、
   `hash_to_row: HashMap<Oid, usize>` 与 `refresh_signature_badges` 的 `RowSignatureMap`）：
   - 代价：10 万行窗口保留全部泳道与 hash 索引及 10 万条 oid hex `String` 键签名映射，是稳态私有常驻
     ~118 MB 的主要组成部分（叠加 `DEFAULT_COMMIT_WINDOW = 100_000`）。
   - 建议：`RowSignatureMap` 键改用 `[u8; 20]`/`Oid`（替代 40 字符 hex `String` 及逐条堆分配），
     `lanes`/`hash_to_row` 评估以可视窗口 ± 预取缓冲替代常驻 10 万行索引（需保留跳转能力折衷）。

## 静置 10 分钟 RSS 采样（长时模式）

- 开关：`--soak-seconds <秒>` 或别名 `--idle-sample <秒>`（对应 `general.soak_seconds`，默认 `0` 跳过；
  `BOSK_PERF_SOAK_SECONDS=600` 或 `general.soak_seconds = 600` 亦可）。
- 方式：启动正常模式 `ui-workbench --state-dir <临时目录> <repo-1m>`（**不加 `--bench`**，不跑脚本化
  滚动/跳转，窗口静置；结束后由 runner 终止并清理临时 state 目录），按 `soak_sample_interval_ms`
  （默认 1000 ms）逐点采样 `rss_bytes` 与 `private_bytes`。
- 输出产物（均在 `--report-dir` 下）：
  - `perf-report.md` / `perf-report.json`：`soak_rss_max_mb`（≤500 MB）与 `soak_rss_growth_mb`
    （≤50 MB，末点减基线端点差）硬门禁行，以及私有端点增长、窗口中位数差等参考行和首尾工作集构成快照；
  - `soak-rss-samples.csv`：完整逐点序列 `elapsed_ms,rss_mb,private_mb`，便于复核趋势而非只看汇总。
- 三组增长统计口径（`compute_growth_stats`，有单元测试覆盖）：
  1. **端点差**（`soak_rss_growth_mb` 门禁值）：末次采样 − 基线采样（时长 >10 s 时基线为首个 ≥5 s 样本，
     短于 10 s 时为中点后首样本），沿用原口径但容易受单点毛刺影响；
  2. **窗口中位数差**（`soak_rss_robust_growth_mb` 信息行）：时长 ≥120 s 时取 `5–65 s` 基线窗口中位数
     与末 `60 s` 尾窗口中位数之差（避开前 5 s 启动瞬态）；短采样取首 1/4 与末 1/4 样本中位数之差；
  3. **OLS 斜率**（运行记录 `metrics.rss_slope_mb_per_min` 与 `soak_rss_growth_mb` 备注）：基线点之后
     全部样本的一元线性回归斜率，单位 MB/min。判断「无泄漏」时以私有口径增长接近 0、斜率接近 0、
     首尾私有常驻快照稳定三者共同佐证，比单看总 WorkingSet 更可靠（页缓存页可增可减）。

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
  说明中）。Linux 下刷新率自动检测未实现，非显式 `--refresh-hz` 时滚动阈值保持严格基准。

## 实测结果与已知边界

### 本机真实严格跑（issue #129 更新后，含完整 10 分钟静置）

- 环境：Windows x86_64 本机（Intel Iris Xe 核显，1920×1080，主显示器 vsync；`EnumDisplaySettingsW`
  `dmDisplayFrequency = 59`，CIM `CurrentRefreshRate = 59`，属 59.94Hz 面板整数报告），
  `rustc 1.101.0 (4fe83d837 2026-12-22)`，release 二进制（`perf-gate.exe` 构建时间 18:37:51 晚于全部源码改动 18:37:41）。
- 命令（严格模式：无 `--ci`、无 `--warn-only`、无 `--relax`）：

  ```sh
  target/release/perf-gate.exe --fixtures C:\Users\ShiningRay\bench-fixtures \
    --soak-seconds 600 --report-dir target/perf-gate-real
  ```

- 时间：2027-01-02 18:38:00 → 18:53:24（UTC+8），总耗时 15m24s，正常跑完无卡死、无遗留孙进程。
- 报告位置（`target/` 已 gitignore，不入库；按上面命令可复现）：
  `target/perf-gate-real/perf-report.md`、`perf-report.json`、`soak-rss-samples.csv`（601 行采样点 + 表头）。
- **总体汇总**：达标 **22** · 未达标 **1** · 警告 0 · 跳过 **0** · 信息 22；退出码 `1`。
  唯一未达标行是保留原口径的 `rss_peak_mb`（总 WorkingSet 峰值 **500.7 MB > 500 MB**，来自 `ui-workbench --bench run 2`），
  **未**通过调大 `rss_max_mb` 或隐藏该行来凑绿。其余全部硬门禁达标：
  - 冷启动 / 首屏：中位 `108.6 ms`（范围 104.1–168.6 ms，10/10 成功）≤ 450 / 300 ms；
  - 滚动（59Hz vsync 等价口径，`refresh_adaptive=true`，未开 relax）：
    - graph：FPS 中位 `59.9`（范围 59.90–60.00，≥57.82）达标；p99 中位 `17.30 ms`（10 次范围 **16.98–19.45 ms**，≤20.34 ms）达标；
    - diff：FPS `60.0`、p99 `17.19 ms`；status：FPS `59.9`、p99 `17.46 ms`；ui-graph：FPS `59.9`、p99 `17.27 ms`；
    - 缓存命中首帧 `cached_select_to_first_frame_ms`：`16.58 ms`（payload applied 仅 `0.39 ms`）≤ 20.34 ms；
  - diff / status 其它：普通切换 `16.58 ms` ≤ 80、50k 骨架 `16.67 ms` ≤ 150、status 加载 `344.9 ms` ≤ 3000；
  - watcher：最小间隔 `800.0 ms` ≥ 500、`1.33` 批/s ≤ 2；ui-graph 首屏 `69.2 ms` ≤ 300、`--verify` 全部 true。

各场景内存实测汇总（同一报告）：

| 场景 | 峰值总 RSS（WorkingSet） | 峰值私有提交 PrivateUsage（上界） | 结束快照私有常驻 | 结束快照 MEM_MAPPED（pack/idx 页缓存） | 结束快照 MEM_IMAGE |
| --- | --- | --- | --- | --- | --- |
| `ui-workbench --bench`（10 次，最大/范围） | 500.7 MB（481.7–500.7，中位 485.37） | 238.2 MB（219.1–238.2） | 最大 119.5 MB（116.7–119.5） | 最大 295.4 MB（典型 292.6） | 43.9–46.6 MB |
| `ui-workbench --diff-bench` | 133.9 MB | 121.1 MB | 76.9 MB | 2.2 MB | 44.7 MB |
| `ui-workbench --status-bench` | 148.5 MB | 138.9 MB | 66.2 MB | 4.3 MB | 43.9 MB |
| `ui-graph --bench --verify` | 479.3 MB | 194.7 MB | 92.1 MB | 292.1 MB | 38.6 MB |
| 私有硬门禁汇总行 `rss_private_peak_mb`（限 300） | — | **238.2 MB（达标）** | — | — | — |
| 原总 RSS 行 `rss_peak_mb`（限 500） | **500.7 MB（未达标）** | — | — | — | — |

可见 `ui-workbench --bench` 与 `ui-graph` 两个加载 10 万提交的场景其 `MEM_MAPPED` 文件映射常驻都在 ~292 MB，
而 diff/status 仅 2–4 MB——这定量解释了为什么总 WorkingSet 在 ~480–523 MB 区间上下波动（本次最小 481.7、最大 500.7，PR #128 曾测到 522.6），
而私有常驻与私有提交上界稳定。若按复议建议以私有口径判定（300 MB 下沿），余量 >60 MB（≥20%）。

**完整 10 分钟静置 RSS（正常模式 `ui-workbench repo-1m`，实际 600.2 s，601 个采样点，间隔 1000 ms）**：

- 峰值：`soak_rss_max_mb` = **483.5 MB ≤ 500（达标）**；峰值私有提交 `PeakPrivateUsage`（静置期）采样最大 **199.6 MB**
  （出现在启动后第 1 s 的加载瞬态；3s 后稳定在 ~151–154 MB）。
- 端点增长：`soak_rss_growth_mb` = **−5.4 MB ≤ 50（达标）**；窗口中位数增长 `soak_rss_robust_growth_mb` = **−6.63 MB**
  （基线 5–65s 中位 `449.09 MB` → 末 60s 中位 `442.45 MB`）；OLS 斜率 = **−0.67 MB/min**。
- 私有口径增长（信息）：`soak_private_growth_mb` 端点差 **+2.98 MB**、窗口中位数差 **+1.88 MB**（152.14 → 154.02 MB）、
  OLS 斜率 **+0.13 MB/min**（受首分钟 152.1→153.3 收敛影响）。
- 首尾工作集构成快照（5s 基线 → 600s 结束）：
  - 总 RSS：447.7 → 442.3 MB；
  - **私有常驻：113.8 → 104.5 MB（−9.3 MB，未增长反而下降）**；
  - **文件映射常驻 `MEM_MAPPED`：292.6 → 292.5 MB（−0.1 MB，完全平稳）**；
  - 镜像常驻 `MEM_IMAGE`：43.8 → 43.9 MB（+0.1 MB）。
- 逐分钟中位数（CSV 实测汇总，分钟 0 含 0–1s 启动瞬态）：

| 分钟 | RSS 中位 (min–max) MB | 私有 PrivateUsage 中位 (min–max) MB |
| --- | --- | --- |
| 0（含启动） | 449.0（1.9–483.5） | 152.1（0.7–199.6） |
| 1 | 450.4（449.6–450.7） | 153.3（152.6–153.8） |
| 2 | 450.4（449.6–450.5） | 153.4（152.5–153.6） |
| 3 | 450.2（449.5–450.6） | 153.4（152.6–153.8） |
| 4 | 450.4（449.5–450.7） | 153.6（152.7–154.1） |
| 5 | 450.6（449.9–450.9） | 153.6（152.8–154.1） |
| 6 | 450.7（449.9–450.9） | 153.7（152.8–154.1） |
| 7 | 450.8（449.9–451.1） | 153.8（152.9–154.1） |
| 8（OS 回收部分共享/镜像页） | 442.3（441.3–450.2） | 153.9（152.7–154.4） |
| 9 | 442.5（441.2–442.7） | 154.0（152.7–154.3） |

结论：10 分钟静置 RSS 与私有内存在启动后均收敛平坦（私有提交第 1→9 分钟中位数 153.3→154.0 MB，约 +0.09 MB/min 且逐分钟增量趋近 0；
私有常驻快照下降 9.3 MB；`MEM_MAPPED` 不变）。未观察到内存泄漏迹象，满足 §6.4「静置 10 分钟 RSS 增长稳定（无泄漏）」。

### 已知边界与未验证项

- **冷启动锚点**：`cold_start_ms` 使用内置 `first_paint_ms`（`RepoSession` 创建→首帧
  提交行上屏），不包含操作系统加载器/进程创建前时间（不改 `ui-workbench` 边界）。
  每次均为全新进程，10 次取中位数；报告说明会标注该口径。
- **120Hz 实机硬件复测未验证**：本机显示器为 1920×1080、驱动报告刷新率 `59` Hz
  （CIM `CurrentRefreshRate` 同为 59，属 59.94Hz 面板整数报告），**没有 120Hz 显示器硬件**。
  120Hz 实机指标（≥110 FPS、p99 <16 ms）未在 120Hz 硬件上验证；本 PR 提供的是刷新率已知时的
  数学等价口径与 Windows 自动检测，120Hz 屏接入后 `perf-gate` 会自动使用原始 110 FPS/16 ms 判据，
  也可在 120Hz 机器上显式 `--refresh-hz 120` 复核严格判据未被放宽。
- **macOS 私有内存口径未实现**：macOS 上 `rss_private_peak_mb` 标「跳过」，`rss_peak_mb` 仍按
  `rss_max_mb = 500` 严格判定；macOS 的 footprint 指标可后续用 `proc_pid_rusage` 的
  `ri_phys_footprint` 补齐。Linux 的 `RssAnon` 口径已实现并有代码路径，但 Linux 实机 GUI 数值未在本机验证。
- **bench 进程收尾与进程树杀（本任务实测修复）**：`ui-graph` 报告后不会自动关窗，`ui-workbench`
  在报告后 hold 2.5s/8s 供外部采样；runner 在收到 `done` 标记时抓一次工作集构成快照（在 bench 埋点
  完成之后，不影响帧耗时），宽限 0.5–1.0s 后结束子进程（表/JSON 记录 `killed_after_done`）。
  原 runner 只 kill 直接子进程：2027-01-02 本机实测 `--bench` 派生的孙进程
  `git rev-parse --absolute-git-dir`（线程挂起、继承 stdout/stderr 管道）在 `ui-workbench` 被 kill 后
  成为孤儿存活 10 分钟以上，管道无 EOF 使 reader 线程 `join()` 永久阻塞、`perf-gate` 卡死且后续
  suite/soak 完全未执行。现改为（`src/proctree.rs`）：Unix spawn 前 `process_group(0)`、结束时
  `kill -9 -<pgid>`；Windows 绑定 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object，结束时先用
  Toolhelp32 快照枚举并终止后代、再 `TerminateJobObject`、`child.kill+wait`、最后再扫一遍孤儿后代；
  `soak` 子进程同样走该树杀逻辑；reader `join` 另有 2s 有界兜底（超时 detach 并在 JSON `flags.readers_detached`
  标注，绝不无限卡死）。配套回归测试 `run_command_reaps_grandchildren_holding_stdout_pipes` 断言
  孙进程睡眠 30s 时 runner 在数秒内结束且 `readers_detached == false`（证明管道确实随树杀关闭）。
- **CI 小夹具**：`--generate-small` 是冒烟规模，**未验证** 1M/50k 全量阈值；全量预算
  仍需在开发机/有完整夹具的 runner 上执行 `full` 模式。
- **watcher 压测**：直接改写 `dirty-50k` 的工作区文件（与 `crates/watcher/tests/stress.rs`
  相同做法）；只读夹具请复制后再跑或跳过 `watcher` suite。
- **全量耗时**：`repo-1m` + 10 次冷启动 + diff/status/watcher + ui-graph（无 200 帧
  上限，10 万行滚动约 4 分钟）全量 bench 约 5–6 分钟；加 `--soak-seconds 600` 约 16 分钟。
- **跨平台 GUI**：三平台 bench 实测依赖 runner 有可用的显示/GPU 环境；Linux headless
  下 `xvfb` + 软件渲染是否成功以实际 CI 结果为准。
