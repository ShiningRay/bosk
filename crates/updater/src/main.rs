//! `bosk-updater` CLI 与独立更新助手入口。
//!
//! 子命令（参数支持 `--key value` 或 `--key=value`）：
//! - `check`：检查更新，stdout 输出 `CheckOutcome` JSON（不下载不安装）。
//! - `download`：检查并下载校验到 staging，stdout 输出 `DownloadedUpdate` 或 `UpToDate` JSON（不安装）。
//! - `install-and-restart`：显式「安装并重启」——检查、下载、派生 `--apply-update` 助手并返回
//!   `InstallHandle` JSON；加 `--wait` 则等待助手完成并输出最终 `ApplyReport`。
//! - `--apply-update --plan <file>`（或 `apply --plan <file>`）：更新助手模式——等待旧进程退出、
//!   原子替换、健康检查/失败回滚、拉起新进程、写状态与结果文件。
//! - `rollback --target <dir> [--backup <dir>] [--reason TEXT]`：从保留的旧版本备份手动回滚；
//!   省略 `--backup` 时自动使用状态文件记录的最近旧版本备份（如 yanked 撤版回滚）。
//! - `state`：打印 `updater-state.json` 内容。

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use serde::Serialize;
use updater::{
    ApplyReport, Channel, InstallOptions, InstallStatus, TargetKind, Updater, UpdaterConfig,
    UpdaterState, apply_plan_from_file,
};

const HELP_TEXT: &str = r#"bosk-updater - Bosk in-app updater CLI and apply helper

USAGE:
  bosk-updater check [OPTIONS]
  bosk-updater download [OPTIONS]
  bosk-updater install-and-restart (--install-dir DIR | --target-exe FILE) [OPTIONS] [--wait]
  bosk-updater --apply-update --plan FILE
  bosk-updater apply --plan FILE
  bosk-updater rollback --target PATH [--backup PATH] [--reason TEXT] [--restart-exe FILE] [--restart-arg ARG ...]
  bosk-updater state [--staging-dir DIR]

COMMON OPTIONS:
  --endpoint URL              Manifest URL or GitHub Releases API endpoint
  --channel stable|beta       Update channel (default stable)
  --current-version VER       Override current version (default CARGO_PKG_VERSION)
  --settings-file FILE        Read update.* from settings.json (flat key map)
  --staging-dir DIR           Staging/state root directory
  --public-key KEY            Ed25519 base64/hex or minisign public key text
  --require-signature         Require a valid signature (needs --public-key)
  --install-id ID             Override install ID used for rollout bucketing (default: persisted state ID)
  --rollout-cohort NAME       Rollout cohort name matched against manifest rollout.cohorts
  --request-timeout-secs N    Manifest/HTTP request timeout seconds

INSTALL OPTIONS:
  --install-dir DIR           Replace portable install directory (or .app bundle dir)
  --target-exe FILE           Replace single executable file (Binary mode)
  --binary-name NAME          Main binary name inside archive
  --wait-pid PID              Wait for this process PID to exit before swapping
  --wait-timeout-secs N       Seconds to wait for old process exit (default 120)
  --restart-arg ARG           Argument passed to relaunched process (repeatable)
  --verify-arg ARG            Health-check argument run before relaunch (repeatable)
  --verify-expect TEXT        Expected substring in health-check stdout
  --no-restart                Replace files only; do not launch process
  --no-keep-backup            Do not keep old-version backup after success
  --helper-exe FILE           Explicit bosk-updater helper executable path
  --wait                      (install-and-restart) wait for helper and print ApplyReport

  -h, --help                  Print this help
  -V, --version               Print version
"#;

#[derive(Debug, Default)]
struct ParsedArgs {
    positional: Vec<String>,
    flags: BTreeMap<String, Vec<String>>,
}

impl ParsedArgs {
    fn parse<I: Iterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut out = Self::default();
        let mut iter = args.peekable();
        while let Some(arg) = iter.next() {
            if let Some(stripped) = arg.strip_prefix("--") {
                let (key, val_opt) = match stripped.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => {
                        let is_bool_flag = matches!(
                            stripped,
                            "require-signature"
                                | "no-restart"
                                | "no-keep-backup"
                                | "wait"
                                | "apply-update"
                                | "help"
                                | "version"
                        );
                        if !is_bool_flag {
                            let next = iter
                                .next()
                                .ok_or_else(|| format!("参数 `--{stripped}` 缺少值"))?;
                            (stripped.to_string(), Some(next))
                        } else {
                            (stripped.to_string(), None)
                        }
                    }
                };
                out.flags
                    .entry(key)
                    .or_default()
                    .push(val_opt.unwrap_or_default());
            } else if arg == "-h" || arg == "-V" {
                let key = if arg == "-h" { "help" } else { "version" };
                out.flags
                    .entry(key.to_string())
                    .or_default()
                    .push(String::new());
            } else {
                out.positional.push(arg);
            }
        }
        Ok(out)
    }

    fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn has_flag(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    fn flag_list(&self, name: &str) -> Vec<String> {
        self.flags.get(name).cloned().unwrap_or_default()
    }

    fn flag_parse<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, String>
    where
        T::Err: std::fmt::Display,
    {
        match self.flag(name) {
            Some(s) => s
                .parse::<T>()
                .map(Some)
                .map_err(|e| format!("参数 `--{name}` 值 `{s}` 非法：{e}")),
            None => Ok(None),
        }
    }
}

fn build_config(args: &ParsedArgs) -> Result<UpdaterConfig, String> {
    let mut cfg = if let Some(sf) = args.flag("settings-file") {
        UpdaterConfig::from_settings_file(Path::new(sf)).map_err(|e| e.to_string())?
    } else {
        UpdaterConfig::default()
    };
    if let Some(ch) = args.flag("channel") {
        cfg.channel = Channel::parse(ch).map_err(|e| e.to_string())?;
    }
    if let Some(ep) = args.flag("endpoint") {
        cfg.endpoint = ep.to_string();
    }
    if let Some(cv) = args.flag("current-version") {
        cfg.current_version = Some(cv.to_string());
    }
    if let Some(sd) = args.flag("staging-dir") {
        cfg.staging_dir = Some(PathBuf::from(sd));
    }
    if let Some(pk) = args.flag("public-key") {
        cfg.public_key = Some(pk.to_string());
    }
    if args.has_flag("require-signature") {
        cfg.require_signature = true;
    }
    if let Some(t) = args.flag_parse::<u64>("request-timeout-secs")? {
        cfg.request_timeout = Duration::from_secs(t.max(1));
    }
    if let Some(id) = args.flag("install-id") {
        cfg.install_id = Some(id.to_string());
    }
    if let Some(cohort) = args.flag("rollout-cohort") {
        cfg.rollout_cohort = Some(cohort.to_string());
    }
    Ok(cfg)
}

fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let s = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    println!("{s}");
    Ok(())
}

fn main() -> ExitCode {
    let raw: Vec<String> = env::args().skip(1).collect();
    let args = match ParsedArgs::parse(raw.into_iter()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("参数错误：{e}");
            return ExitCode::from(2);
        }
    };

    if args.has_flag("help") || args.positional.first().map(String::as_str) == Some("help") {
        println!("{HELP_TEXT}");
        return ExitCode::SUCCESS;
    }
    if args.has_flag("version") {
        println!("bosk-updater {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    // `--apply-update --plan <file>` 更新助手模式。
    if args.has_flag("apply-update") {
        return run_apply_plan_cli(&args);
    }

    let sub = args
        .positional
        .first()
        .map(String::as_str)
        .unwrap_or("help");
    match sub {
        "check" => match run_check(&args) {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::from(1)
            }
        },
        "download" => match run_download(&args) {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::from(1)
            }
        },
        "install-and-restart" => match run_install_and_restart(&args) {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::from(1)
            }
        },
        "apply" | "--apply-update" => run_apply_plan_cli(&args),
        "rollback" => match run_rollback(&args) {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::from(1)
            }
        },
        "state" => {
            let mut cfg = UpdaterConfig::default();
            if let Some(sd) = args.flag("staging-dir") {
                cfg.staging_dir = Some(PathBuf::from(sd));
            }
            let st = UpdaterState::load_lossy(&cfg.state_file());
            let _ = print_json(&st);
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("未知子命令 `{other}`\n{HELP_TEXT}");
            ExitCode::from(2)
        }
    }
}

fn run_check(args: &ParsedArgs) -> Result<ExitCode, String> {
    let cfg = build_config(args)?;
    let updater = Updater::new(cfg).map_err(|e| e.to_string())?;
    let outcome = updater.check().map_err(|e| e.to_string())?;
    print_json(&outcome)?;
    Ok(ExitCode::SUCCESS)
}

fn run_download(args: &ParsedArgs) -> Result<ExitCode, String> {
    let cfg = build_config(args)?;
    let updater = Updater::new(cfg).map_err(|e| e.to_string())?;
    match updater.check().map_err(|e| e.to_string())? {
        updater::CheckOutcome::UpdateAvailable(u) => {
            let dl = updater.download(&u).map_err(|e| e.to_string())?;
            print_json(&dl)?;
            Ok(ExitCode::SUCCESS)
        }
        other => {
            // UpToDate / NotInRollout / Frozen / RollbackRequired：不下载，输出结构化结论。
            print_json(&other)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run_install_and_restart(args: &ParsedArgs) -> Result<ExitCode, String> {
    let cfg = build_config(args)?;
    let updater = Updater::new(cfg).map_err(|e| e.to_string())?;

    let mut opts = InstallOptions::default();
    if let Some(dir) = args.flag("install-dir") {
        opts.target = PathBuf::from(dir);
        opts.kind = TargetKind::Directory;
    } else if let Some(exe) = args.flag("target-exe") {
        opts.target = PathBuf::from(exe);
        opts.kind = TargetKind::Binary;
    } else {
        return Err(
            "install-and-restart 必须指定 `--install-dir DIR` 或 `--target-exe FILE`".to_string(),
        );
    }
    if let Some(bn) = args.flag("binary-name") {
        opts.binary_name = Some(bn.to_string());
    }
    opts.wait_pid = args.flag_parse::<u32>("wait-pid")?;
    if let Some(t) = args.flag_parse::<u64>("wait-timeout-secs")? {
        opts.wait_timeout = Duration::from_secs(t.max(1));
    }
    opts.restart_args = args.flag_list("restart-arg");
    let verify_args = args.flag_list("verify-arg");
    if !verify_args.is_empty() {
        opts.verify_args = Some(verify_args);
    }
    opts.verify_expect_substring = args.flag("verify-expect").map(str::to_string);
    opts.no_restart = args.has_flag("no-restart");
    if args.has_flag("no-keep-backup") {
        opts.keep_backup = false;
    }
    opts.helper_exe = args.flag("helper-exe").map(PathBuf::from);
    opts.previous_version = Some(updater.current_version());

    match updater.check().map_err(|e| e.to_string())? {
        updater::CheckOutcome::UpToDate => {
            print_json(&serde_json::json!({
                "status": "up_to_date",
                "current": updater.current_version(),
            }))?;
            Ok(ExitCode::SUCCESS)
        }
        updater::CheckOutcome::UpdateAvailable(u) => {
            let dl = updater.download(&u).map_err(|e| e.to_string())?;
            let handle = updater
                .install_and_restart(&dl, opts)
                .map_err(|e| e.to_string())?;
            if args.has_flag("wait") {
                let report: ApplyReport = handle
                    .wait_report(Duration::from_secs(opts_wait_total_secs(args)))
                    .map_err(|e| e.to_string())?;
                let code = exit_code_for_report(&report);
                print_json(&report)?;
                Ok(code)
            } else {
                print_json(&serde_json::json!({
                    "status": "scheduled",
                    "plan_path": handle.plan_path,
                    "result_file": handle.result_file,
                    "state_file": handle.state_file,
                    "helper_pid": handle.helper_pid,
                    "helper_log": handle.helper_log,
                }))?;
                Ok(ExitCode::SUCCESS)
            }
        }
        other => {
            // NotInRollout / Frozen / RollbackRequired：不下载、不安装、不派生助手。
            print_json(&other)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn opts_wait_total_secs(args: &ParsedArgs) -> u64 {
    let wait_pid_secs = args
        .flag_parse::<u64>("wait-timeout-secs")
        .ok()
        .flatten()
        .unwrap_or(120);
    // 等待退出 + 替换/健康检查余量。
    wait_pid_secs.saturating_add(180)
}

fn run_apply_plan_cli(args: &ParsedArgs) -> ExitCode {
    let Some(plan_path) = args.flag("plan") else {
        eprintln!("`--apply-update` / `apply` 需要 `--plan <ApplyPlan.json>`");
        return ExitCode::from(2);
    };
    match apply_plan_from_file(Path::new(plan_path)) {
        Ok(report) => {
            let code = exit_code_for_report(&report);
            if let Err(e) = print_json(&report) {
                eprintln!("{e}");
            }
            code
        }
        Err(e) => {
            eprintln!("执行安装计划失败：{e}");
            ExitCode::from(4)
        }
    }
}

fn exit_code_for_report(report: &ApplyReport) -> ExitCode {
    match report.status {
        InstallStatus::Succeeded => ExitCode::SUCCESS,
        InstallStatus::RolledBack => ExitCode::from(3),
        _ => ExitCode::from(4),
    }
}

fn run_rollback(args: &ParsedArgs) -> Result<ExitCode, String> {
    let target = args
        .flag("target")
        .ok_or_else(|| "rollback 需要 `--target <path>`".to_string())?;
    let restart_exe = args.flag("restart-exe").map(PathBuf::from);
    let restart_args = args.flag_list("restart-arg");
    let staging = args.flag("staging-dir").map(PathBuf::from);
    let reason = args.flag("reason");

    let report = if let Some(backup) = args.flag("backup") {
        let state_file = staging.map(|d| d.join(updater::STATE_FILE_NAME));
        let restored_version = args.flag("restored-version");
        updater::apply::rollback_to_backup_with_reason(
            Path::new(backup),
            Path::new(target),
            restart_exe.as_deref(),
            &restart_args,
            state_file.as_deref(),
            reason,
            restored_version,
        )
        .map_err(|e| e.to_string())?
    } else {
        // 省略 --backup：使用状态文件记录的最近旧版本备份（yanked 撤版/升级后回滚）。
        let mut cfg = UpdaterConfig::default();
        if let Some(sd) = staging {
            cfg.staging_dir = Some(sd);
        }
        let up = Updater::new(cfg).map_err(|e| e.to_string())?;
        up.rollback_to_previous(
            Path::new(target),
            restart_exe.as_deref(),
            &restart_args,
            reason,
        )
        .map_err(|e| e.to_string())?
    };
    print_json(&report)?;
    Ok(ExitCode::SUCCESS)
}
