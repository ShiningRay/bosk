//! perf-gate 可执行入口：解析 CLI -> 运行门禁 -> 打印 Markdown 对照表并写 JSON/MD 报告。

use std::path::PathBuf;
use std::process::ExitCode;

use perf_gate::{Options, run};

const USAGE: &str = "\
perf-gate — Bosk §6.4 性能门禁（issue #43）

用法:
  perf-gate [OPTIONS]

夹具与配置:
  --fixtures <DIR>        夹具根目录（默认 $BOSK_PERF_FIXTURES 或
                          Windows: C:\\Users\\ShiningRay\\bench-fixtures；
                          其他: $HOME/bench-fixtures）
  --repo-1m <DIR>         覆盖 repo-1m 路径（默认 <fixtures>/repo-1m）
  --dirty-50k <DIR>       覆盖 dirty-50k 路径（默认 <fixtures>/dirty-50k）
  --config <FILE>         外部 TOML 预算叠加（覆盖内置 budget.toml 的部分键）
  --set <KEY=VALUE>       覆盖任意配置键（可重复；如 --set cold_runs=3）
  --limit <KEY=VALUE>     覆盖阈值键（可重复；如 --limit graph_first_paint_ms=350）
  --cold-runs <N>         冷启动 / graph bench 重复次数（默认 10，取中位数）
  --soak-seconds <N>      静置 RSS 采样秒数（默认 0 跳过；§6.4 完整验证用 600）
  --idle-sample <N>       --soak-seconds 的长时静置采样别名（如 --idle-sample 600，写 soak-rss-samples.csv）
  --refresh-hz <HZ>       显示器刷新率（默认 0=自动检测；Windows 自动检测，其它平台未知时保持 120Hz 严格基准）
  --generate-small        生成/使用小型合成夹具 repo-small / dirty-small 快速冒烟
  --regenerate-small      重建小型合成夹具

运行与策略:
  --suites <LIST>         逗号分隔：graph,diff,status,watcher,uigraph,soak
                          或 all / none（默认 all）
  --warn-only             未达标仅告警，退出码保持 0
  --ci                    等价于 --warn-only + 阈值放宽 ci_relax_multiplier（默认 1.5×）
  --relax <FACTOR>        显式阈值放宽倍数（上限 ×FACTOR，下限 ÷FACTOR）
  --workbench-bin <PATH>  ui-workbench 可执行文件（默认找同目录/target）
  --uigraph-bin <PATH>    ui-graph 可执行文件
  --report-dir <DIR>      报告输出目录（默认 target/perf-gate；
                          写 perf-report.md 与 perf-report.json）

环境变量:
  BOSK_PERF_FIXTURES / BOSK_BENCH_FIXTURES   夹具根目录
  BOSK_PERF_CONFIG                          外部 TOML 配置
  BOSK_PERF_COLD_RUNS, BOSK_PERF_SOAK_SECONDS, BOSK_PERF_REFRESH_HZ, ...
  BOSK_PERF_LIMIT_GRAPH_FIRST_PAINT_MS, ... 单阈值覆盖
  BOSK_PERF_WARN_ONLY=1, BOSK_PERF_RELAX=1.5, BOSK_PERF_SUITES=graph,diff
  BOSK_UI_WORKBENCH_BIN, BOSK_UI_GRAPH_BIN

退出码: 0 通过/跳过/warn-only；1 存在未达标项；2 参数或运行错误
  -h, --help              显示本帮助
  -V, --version           显示版本
";

fn parse_key_value(raw: &str, flag: &str) -> Result<(String, String), String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(format!("{flag} 需要 KEY=VALUE，收到 {raw:?}"));
    };
    let key = key.trim();
    let value = value.trim();
    if key.is_empty() || value.is_empty() {
        return Err(format!("{flag} 的 KEY/VALUE 不能为空: {raw:?}"));
    }
    Ok((key.to_string(), value.to_string()))
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} 缺少参数值"))
}

fn parse_args() -> Result<Option<Options>, String> {
    let mut opts = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("perf-gate {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--fixtures" => opts.fixtures_dir = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--repo-1m" => opts.repo_1m = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--dirty-50k" => opts.dirty_50k = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--config" => opts.config_path = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--report-dir" => opts.report_dir = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--workbench-bin" => {
                opts.workbench_bin = Some(PathBuf::from(next_value(&mut args, &arg)?))
            }
            "--uigraph-bin" => opts.uigraph_bin = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--set" => {
                let raw = next_value(&mut args, &arg)?;
                opts.sets.push(parse_key_value(&raw, "--set")?);
            }
            "--limit" => {
                let raw = next_value(&mut args, &arg)?;
                opts.limits.push(parse_key_value(&raw, "--limit")?);
            }
            "--cold-runs" => {
                let raw = next_value(&mut args, &arg)?;
                opts.cold_runs = Some(
                    raw.parse::<u32>()
                        .map_err(|_| format!("--cold-runs 需要非负整数，收到 {raw:?}"))?,
                );
            }
            "--soak-seconds" => {
                let raw = next_value(&mut args, &arg)?;
                opts.soak_seconds = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("--soak-seconds 需要非负整数，收到 {raw:?}"))?,
                );
            }
            "--idle-sample" => {
                let raw = next_value(&mut args, &arg)?;
                opts.soak_seconds = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("--idle-sample 需要非负整数秒数，收到 {raw:?}"))?,
                );
            }
            "--refresh-hz" => {
                let raw = next_value(&mut args, &arg)?;
                opts.refresh_hz = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--refresh-hz 需要非负整数 Hz（0=自动），收到 {raw:?}")
                })?);
            }
            "--suites" => opts.suites = Some(next_value(&mut args, &arg)?),
            "--relax" => {
                let raw = next_value(&mut args, &arg)?;
                opts.relax = Some(
                    raw.parse::<f64>()
                        .map_err(|_| format!("--relax 需要数值，收到 {raw:?}"))?,
                );
            }
            "--warn-only" => opts.warn_only = true,
            "--ci" => opts.ci = true,
            "--generate-small" => opts.generate_small = true,
            "--regenerate-small" => {
                opts.regenerate_small = true;
                opts.generate_small = true;
            }
            other => {
                return Err(format!("未知参数: {other}（使用 --help 查看用法）"));
            }
        }
    }
    Ok(Some(opts))
}

fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(Some(opts)) => opts,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("perf-gate: {err}");
            return ExitCode::from(2);
        }
    };
    match run(opts) {
        Ok(outcome) => {
            print!("{}", outcome.markdown);
            println!(
                "perf-gate: status={} exit={} report={} json={}",
                outcome.report.overall_status(),
                outcome.report.exit_code(),
                outcome.markdown_path.display(),
                outcome.json_path.display()
            );
            let code = outcome.report.exit_code();
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(code as u8)
            }
        }
        Err(err) => {
            eprintln!("perf-gate: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_key_value_requires_both_sides() {
        assert_eq!(
            parse_key_value("cold_runs=3", "--set").unwrap(),
            ("cold_runs".to_string(), "3".to_string())
        );
        assert_eq!(
            parse_key_value("graph_first_paint_ms = 350", "--limit").unwrap(),
            ("graph_first_paint_ms".to_string(), "350".to_string())
        );
        assert!(parse_key_value("cold_runs", "--set").is_err());
        assert!(parse_key_value("=3", "--set").is_err());
        assert!(parse_key_value("cold_runs=", "--set").is_err());
    }
}
