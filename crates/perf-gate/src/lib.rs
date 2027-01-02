//! Bosk 性能门禁库（docs/plan.md §6.4 / §7 Phase 3，issue #43）。
//!
//! 模块划分：
//! - [`config`]：预算阈值（内置 budget.toml + 外部配置 + 环境变量/命令行覆盖）
//! - [`bench_parse`]：解析 `BENCH` / `DIFFBENCH` / `STATUSBENCH` / `VERIFY` 输出
//! - [`display`]：显示器刷新率检测与低刷屏 vsync 等价预算口径（issue #129）
//! - [`runner`]：子进程 argv 数组执行、冷启动中位数、外部 RSS 采样、watcher 压测
//! - [`report`]：阈值评估、对照表（Markdown/文本）与 JSON 报告
//! - [`fixture`]：夹具定位、缺失提示与 `--generate-small` 小型合成夹具
//! - [`proctree`]：子进程树管控（Job Object / 进程组）与遗留孙进程清理
//! - [`rss`]：跨平台外部 RSS / 私有内存 / 工作集构成采样（Win32 / `/proc` / libproc）
//! - [`stats`]：中位数等简单统计

pub mod bench_parse;
pub mod config;
pub mod display;
pub mod fixture;
pub mod proctree;
pub mod report;
pub mod rss;
pub mod runner;
pub mod stats;

pub use runner::{Options, RunOutcome, run};
