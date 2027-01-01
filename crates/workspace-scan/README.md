# workspace-scan

Bosk 目录扫描与仓库发现核心（`docs/plan.md` §10.2 / GitHub issue #49 核心部分）。
本 crate 不含 UI；仓库列表面板拆分到后续独立 issue，不修改 `crates/ui-workbench`。

## 能力

- **并行遍历 + 仓库根停止下探**：发现仓库根后不再进入其内部，天然排除嵌套仓库
  与 submodule 工作树；结果按路径确定性排序。
- **仓库识别（纯路径解析，不 spawn 进程）**：
  - `.git` 目录 → `RepoKind::Repo`；
  - `.git` 文件首行 `gitdir: <path>`（相对路径基于仓库目录解析）：
    - `<主仓>/.git/worktrees/...` → `RepoKind::Worktree`，`worktree_of = 主仓根`；
    - `<主仓>/.git/modules/...` → submodule，不进 `repos` 列表，记入
      `RepoGroup::submodules`（**不进仓库列表**）；
    - 其它路径 → `RepoKind::Repo`，`gitdir` 字段保留解析结果，调用方可在“打开”
      阶段用 `verify_toplevel_with_git`（`git rev-parse --show-toplevel`）复核；
  - bare 仓库（`HEAD` + `objects/` + `refs/`）默认排除（`stats.bare_skipped`），
    `ScanConfig::include_bare = true` 时纳入（`kind = Repo`, `is_bare = true`）。
- **安全/剪枝**：
  - Unix 用 `(dev, ino)` 集合防符号链接环；Windows 用规范真实路径集合（对
    符号链接/junction 调 `canonicalize` 解析目标，普通目录由父真实路径拼接）；
  - 默认剪枝清单 `node_modules`、`target`、`build`、`dist`、`.cache`、`vendor`
    （与 `crates/watcher` 一致）+ `custom_prune_globs` 自定义 glob（`*`、`**`、`?`、
    `[...]`；不含 `/` 匹配目录名，含 `/` 匹配相对扫描根路径）；
  - `max_depth` 可配（扫描根深度 0，默认 `None` 不限）；`concurrency` 可配
    （默认逻辑核数钳制 1..=8）。
- **结果模型**：`DiscoveredRepo` / `RepoGroup { main, worktrees, submodules }` /
  `ScanReport { root, repos, groups, stats }`；`ScanStats` 含耗时与剪枝、深度、
  环、bare、畸形 `.git`、IO 错误计数。
- **缓存**：`ScanCache` JSON（`version` + `timestamp_unix_secs` + root/config/
  repos/groups/stats），`save` / `load` / `load_if_valid` / `is_valid_for`；
  版本不匹配返回 `UnsupportedCacheVersion`。
- **增量重扫入口**（选定方案：可注入入口，不自带 OS 监听线程）：
  - 外部 watcher（`notify` / `crates/watcher` 等）把路径事件交给
    `RescanDebouncer`（默认 2s 尾沿防抖，纯状态机、`Instant` 可注入）；
  - 防抖到期后调用 `WorkspaceScanner::rescan(root, &previous)`，返回
    `IncrementalScan { report, diff }`，`ScanDiff` 给出 added/removed/changed
    仓库与 groups 是否变化。`rescan` 当前实现为完整重扫后做仓库级 diff（在
    10 万目录预算内），未做按路径局部重扫。

## 快速用法

```rust
use workspace_scan::{ScanCache, ScanConfig, WorkspaceScanner};

let scanner = WorkspaceScanner::new(ScanConfig::default());
let report = scanner.scan(std::path::Path::new("."))?;
println!("found {} repos in {:?}", report.repos.len(), report.stats.elapsed);

let cache = ScanCache::now(&report, scanner.config());
cache.save(std::path::Path::new("scan-cache.json"))?;
let loaded = ScanCache::load(std::path::Path::new("scan-cache.json"))?;

let incremental = scanner.rescan(std::path::Path::new("."), &loaded.into_report())?;
println!("added/removed/changed = {}/{}/{}",
    incremental.diff.added.len(),
    incremental.diff.removed.len(),
    incremental.diff.changed.len());
```

## 测试

`cargo test -p workspace-scan` 覆盖：

- 单元：glob 语义、路径词法规范化、gitdir 文件解析（worktree / modules / 其它 /
  畸形）、防抖器 2s 尾沿与路径合并；
- `tests/fixture_scan.rs`（真实临时目录夹具）：嵌套仓库不下探、linked worktree、
  submodule 不进列表且归组、bare 默认排除/可配置纳入、符号链接/junction 环、
  默认剪枝清单（6 个目录）、自定义 glob、深度上限、畸形 `.git` 处理、单线程/并行
  结果一致、扫描根自身为仓库、错误根；
- `tests/real_git_fixtures.rs`：真实 `git init` / `git worktree add` /
  `git submodule add` / `git init --bare` 生成的真实 `.git` 文件形态，及
  `verify_toplevel_with_git` 复核；
- `tests/cache_and_incremental.rs`：缓存 roundtrip、版本/损坏/配置不匹配、增/删/
  改仓库后的增量重扫 diff、无变化 diff 为空、外部 watcher 注入入口；
- `tests/bench_100k.rs`：10 万目录基准（默认 `#[ignore]`，显式命令见下）。

## 10 万目录基准

执行：

```sh
cargo test -p workspace-scan --release bench_100k -- --ignored --nocapture
```

合成方式（真实文件系统临时目录，运行后清理）：50 个一级目录 × 50 个二级目录
（2,500 个容器目录），每个二级目录下 40 个叶子目录（共 100,000 个叶子目录），
其中 30 个叶子目录带 `.git` 目录作为仓库根；扫描根 + 容器目录 + 叶子目录共
102,551 个目录。只对 `WorkspaceScanner::scan` 计时（不含建树/清理）。

实测记录（本机 `DESKTOP-IBMH65K`，Windows 10.0.26300，11th Gen Intel Core
i7-1165G7 @ 2.80GHz，8 逻辑核，rustc 1.101.0，release profile，默认 8 线程）：

- 建树 15.156s；扫描 **2.913s**（`dirs_scanned=102551`, `repos=30`,
  `io_errors=0`）；断言 `< 5s` 通过。
- 优化前（Windows 对每个目录额外 `metadata` 一次）扫描 5.065s；改为普通目录
  复用 `DirEntry::file_type` 后降到 2.913s。

未验证项：
- 仅在 Windows 实机跑过测试与基准；Unix 分支（`(dev, ino)` + `symlink`）按代码
  路径实现但未在本机实际执行。
- 未接入真实根目录 OS watcher 事件流（按任务允许的“可注入扫描入口”方案，
  防抖器与重扫入口已有测试）。
