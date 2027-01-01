//! `gen-dirty`: build a repository whose working tree holds N files with
//! ~10% modified and ~5% untracked entries, mimicking a large in-progress
//! development workspace.
//!
//! Layout: two phases. The baseline commit contains the clean files plus the
//! files that will later be modified (95% of N). After it lands, the modified
//! files are rewritten and the untracked files are created, so `git status`
//! reports ~15% of N dirty entries in total.

use crate::args::Args;
use crate::content;
use crate::gitcli;
use crate::rng::{splitmix64, Rng};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Number of subdirectories the generated files are spread across.
const DIRS: u64 = 100;

struct Config {
    files: u64,
    out: PathBuf,
    seed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Class {
    Clean,
    Modified,
    Untracked,
}

/// Deterministic per-index classification: 2/20 modified (10%),
/// 1/20 untracked (5%), rest clean (85%).
fn class_of(i: u64, seed: u64) -> Class {
    match splitmix64(i ^ seed.rotate_left(17)) % 20 {
        0 | 1 => Class::Modified,
        2 => Class::Untracked,
        _ => Class::Clean,
    }
}

fn file_rel_path(i: u64) -> String {
    format!("work/dir_{:02}/file_{:06}.txt", i % DIRS, i)
}

pub fn run(argv: &[String]) {
    if let Err(e) = try_run(argv) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn try_run(argv: &[String]) -> Result<(), String> {
    let args = Args::parse(argv)?;
    args.reject_unknown(&["files", "out", "seed"])?;
    let files = args.u64("files")?.unwrap_or(50_000);
    if files == 0 {
        return Err("--files must be >= 1".into());
    }
    let out = args.require_out()?;
    let seed = args.u64("seed")?.unwrap_or(42);
    let cfg = Config { files, out, seed };
    generate(&cfg)
}

fn generate(cfg: &Config) -> Result<(), String> {
    let started = Instant::now();
    let dir: &Path = &cfg.out;
    if dir.exists() {
        let non_empty = fs::read_dir(dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .next()
            .is_some();
        if non_empty && !dir.join(".git").exists() {
            return Err(format!(
                "target {} exists and is not empty; use a fresh directory",
                dir.display()
            ));
        }
    }
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    if !dir.join(".git").exists() {
        gitcli::git(dir, &["init", "-b", "main"]).map_err(|e| format!("git init failed: {e}"))?;
    }
    gitcli::git(dir, &["config", "core.autocrlf", "false"])
        .map_err(|e| format!("git config failed: {e}"))?;
    gitcli::git(dir, &["config", "commit.gpgsign", "false"])
        .map_err(|e| format!("git config failed: {e}"))?;
    gitcli::git(dir, &["config", "user.name", "Bosk Bench"])
        .map_err(|e| format!("git config failed: {e}"))?;
    gitcli::git(dir, &["config", "user.email", "bench@bosk.local"])
        .map_err(|e| format!("git config failed: {e}"))?;
    gitcli::git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"])
        .map_err(|e| format!("setting HEAD failed: {e}"))?;

    // Count classes up front so the summary is exact.
    let (mut clean, mut modified, mut untracked) = (0u64, 0u64, 0u64);
    for i in 0..cfg.files {
        match class_of(i, cfg.seed) {
            Class::Clean => clean += 1,
            Class::Modified => modified += 1,
            Class::Untracked => untracked += 1,
        }
    }

    // Pre-create the subdirectories once.
    for d in 0..DIRS.min(cfg.files) {
        let p = dir.join(format!("work/dir_{d:02}"));
        fs::create_dir_all(&p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
    }

    // Phase 1: baseline commit with clean + soon-to-be-modified files.
    let mut rng = Rng::new(cfg.seed ^ 0xA5A5_A5A5);
    for i in 0..cfg.files {
        if class_of(i, cfg.seed) != Class::Untracked {
            let rel = file_rel_path(i);
            let body = content::blob(i, &rel, &mut rng, i % 7 == 0, Some("baseline"));
            fs::write(dir.join(&rel), &body)
                .map_err(|e| format!("cannot write {rel}: {e}"))?;
        }
    }
    gitcli::git(dir, &["add", "-A"]).map_err(|e| format!("git add failed: {e}"))?;
    gitcli::git(dir, &["commit", "-q", "-m", "bench: baseline snapshot"])
        .map_err(|e| format!("git commit failed: {e}"))?;

    // Phase 2: apply the dirt.
    for i in 0..cfg.files {
        let class = class_of(i, cfg.seed);
        if class == Class::Clean {
            continue;
        }
        let rel = file_rel_path(i);
        let state = if class == Class::Modified {
            "modified"
        } else {
            "untracked"
        };
        let body = content::blob(i, &rel, &mut rng, i % 7 == 0, Some(state));
        fs::write(dir.join(&rel), &body).map_err(|e| format!("cannot write {rel}: {e}"))?;
    }

    let elapsed = started.elapsed().as_secs_f64();
    let n = cfg.files;
    println!("gen-dirty complete");
    println!("  repo: {}", dir.display());
    println!(
        "  files: {n} total (clean {clean}, modified {modified} ({:.1}%), untracked {untracked} ({:.1}%))",
        modified as f64 / n as f64 * 100.0,
        untracked as f64 / n as f64 * 100.0
    );
    println!(
        "  expected `git status --porcelain` lines: {} (modified {modified} + untracked {untracked})",
        modified + untracked
    );
    println!("  elapsed: {elapsed:.2}s");
    println!(
        "  verify: git -C {} status --porcelain | Measure-Object -Line",
        dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_distribution_matches_target_ratios() {
        let n = 20_000u64;
        let (mut m, mut u) = (0u64, 0u64);
        for i in 0..n {
            match class_of(i, 42) {
                Class::Modified => m += 1,
                Class::Untracked => u += 1,
                Class::Clean => {}
            }
        }
        assert!((m as f64 / n as f64 - 0.10).abs() < 0.01, "modified ratio {}", m as f64 / n as f64);
        assert!((u as f64 / n as f64 - 0.05).abs() < 0.01, "untracked ratio {}", u as f64 / n as f64);
    }

    #[test]
    fn classification_is_deterministic() {
        for i in 0..1000u64 {
            assert_eq!(class_of(i, 42), class_of(i, 42));
        }
    }
}
