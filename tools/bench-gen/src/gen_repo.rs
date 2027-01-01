//! `gen-repo`: build a synthetic repository by streaming a fast-import data
//! stream into `git fast-import`.
//!
//! Topology: a root commit on `main`, then segments of exactly [`SEGMENT`]
//! commits — 24 commits on a feature branch, 25 independent commits on
//! `main`, and one merge back into `main` (24 + 25 + 1 = 50). Feature branch
//! names cycle over `--branches M` names. Every commit touches 3-8 files
//! from a bounded path pool; ~30% of touched files carry Chinese content,
//! with occasional dedicated Chinese documents and create/delete churn on
//! temporary scratch files.

use crate::args::Args;
use crate::content;
use crate::gitcli;
use crate::rng::Rng;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

/// Commits per fork/merge segment.
const SEGMENT: u64 = 50;
/// Feature commits per full segment (first one forks from `main`).
const SEG_FEAT: u64 = 24;
/// Independent `main` commits per full segment.
const SEG_MAIN: u64 = 25;
/// Size of the rotating path pool that commits keep modifying.
const POOL: u64 = 256;
const POOL_MODULES: u64 = 32;
/// Bounded number of generated Chinese changelog documents (slots reused).
const ZH_DOC_SLOTS: u64 = 500;
/// Bounded number of temporary scratch files that get created and deleted.
const TMP_SLOTS: u64 = 64;
/// First commit timestamp: 2020-01-01T00:00:00Z; +60s per commit.
const BASE_TS: u64 = 1_577_836_800;

struct Config {
    commits: u64,
    branches: u64,
    out: PathBuf,
    seed: u64,
    checkpoint_every: u64,
}

pub fn run(argv: &[String]) {
    if let Err(e) = try_run(argv) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn try_run(argv: &[String]) -> Result<(), String> {
    let args = Args::parse(argv)?;
    args.reject_unknown(&["commits", "out", "branches", "seed", "checkpoint-every"])?;
    let commits = args
        .u64("commits")?
        .ok_or("missing required --commits N")?;
    if commits == 0 {
        return Err("--commits must be >= 1".into());
    }
    let out = args.require_out()?;
    let branches = args.u64("branches")?.unwrap_or(4);
    if branches == 0 {
        return Err("--branches must be >= 1".into());
    }
    let seed = args.u64("seed")?.unwrap_or(42);
    let checkpoint_every = args.u64("checkpoint-every")?.unwrap_or(0);
    let cfg = Config {
        commits,
        branches,
        out,
        seed,
        checkpoint_every,
    };
    generate(&cfg)
}

fn generate(cfg: &Config) -> Result<(), String> {
    let started = Instant::now();
    let dir: &Path = &cfg.out;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    if !dir.join(".git").exists() {
        gitcli::git(dir, &["init", "-b", "main"])
            .map_err(|e| format!("git init failed: {e}"))?;
    }
    // Make HEAD deterministic even when reusing an existing repository.
    gitcli::git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"])
        .map_err(|e| format!("setting HEAD failed: {e}"))?;
    gitcli::git(dir, &["config", "core.autocrlf", "false"])
        .map_err(|e| format!("git config failed: {e}"))?;

    let mut child = Command::new("git")
        .args(["fast-import", "--force", "--done"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot spawn git fast-import: {e}"))?;
    let result = drive_import(&mut child, cfg);
    match result {
        Ok(stats) => {
            let status = child
                .wait()
                .map_err(|e| format!("waiting for fast-import failed: {e}"))?;
            if !status.success() {
                return Err(format!("git fast-import exited with {status}"));
            }
            // Populate index + worktree so the fixture repo has a clean status.
            gitcli::git(dir, &["reset", "-q", "--hard"])
                .map_err(|e| format!("git reset failed: {e}"))?;
            let elapsed = started.elapsed().as_secs_f64();
            println!("gen-repo complete");
            println!("  repo: {}", dir.display());
            println!(
                "  commits: {} (merges: {}, feature forks: {})",
                stats.commits, stats.merges, stats.branch_forks
            );
            println!("  elapsed: {elapsed:.2}s");
            println!(
                "  verify: git -C {} rev-list --count HEAD",
                dir.display()
            );
            Ok(())
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("generation failed: {e}"))
        }
    }
}

fn drive_import(child: &mut Child, cfg: &Config) -> io::Result<Stats> {
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("fast-import stdin unavailable"))?;
    let mut w = BufWriter::with_capacity(1 << 20, stdin);
    let stats = write_stream(&mut w, cfg)?;
    w.flush()?;
    drop(w); // close fast-import's stdin so it can finish
    Ok(stats)
}

struct Stats {
    commits: u64,
    merges: u64,
    branch_forks: u64,
}

enum Change {
    Write { path: String, chinese: bool },
    Delete(String),
}

struct Ctx<'a, W: Write> {
    w: &'a mut W,
    rng: Rng,
    mark: u64,
    ts: u64,
    commit_no: u64,
    merges: u64,
    branch_forks: u64,
    zh_docs: u64,
    tmp_live: Vec<u64>,
    checkpoint_every: u64,
    since_checkpoint: u64,
}

impl<'a, W: Write> Ctx<'a, W> {
    fn next_mark(&mut self) -> u64 {
        self.mark += 1;
        self.mark
    }

    /// Emit one commit (header + parents + file changes) and return its mark.
    fn commit(
        &mut self,
        refname: &str,
        from: Option<u64>,
        merge: Option<u64>,
        msg: &str,
        changes: &[Change],
    ) -> io::Result<u64> {
        let m = self.next_mark();
        write!(self.w, "commit {refname}\nmark :{m}\n")?;
        let who = format!("Bosk Bench <bench@bosk.local> {} +0000", self.ts);
        self.ts += 60;
        write!(self.w, "author {who}\ncommitter {who}\n")?;
        write_data(&mut self.w, msg.as_bytes())?;
        if let Some(p) = from {
            writeln!(self.w, "from :{p}")?;
        }
        if let Some(p) = merge {
            writeln!(self.w, "merge :{p}")?;
        }
        for ch in changes {
            match ch {
                Change::Write { path, chinese } => {
                    let body = content::blob(self.commit_no, path, &mut self.rng, *chinese, None);
                    writeln!(self.w, "M 100644 inline {path}")?;
                    write_data(&mut self.w, &body)?;
                }
                Change::Delete(path) => {
                    writeln!(self.w, "D {path}")?;
                }
            }
        }
        self.w.write_all(b"\n")?;
        self.commit_no += 1;
        self.since_checkpoint += 1;
        Ok(m)
    }

    /// Pick 3-8 distinct pool files to modify, plus occasional extras.
    fn pick_changes(&mut self) -> Vec<Change> {
        let k = 3 + self.rng.below(6);
        let mut chosen = BTreeSet::new();
        while (chosen.len() as u64) < k {
            chosen.insert(self.rng.below(POOL));
        }
        let mut changes: Vec<Change> = chosen
            .into_iter()
            .map(|i| {
                let chinese = self.rng.below(10) < 3;
                Change::Write {
                    path: pool_path(i),
                    chinese,
                }
            })
            .collect();
        // Occasionally add/refresh a dedicated Chinese changelog document.
        if self.rng.below(5) == 0 {
            let slot = self.zh_docs % ZH_DOC_SLOTS;
            self.zh_docs += 1;
            changes.push(Change::Write {
                path: zh_doc_path(slot),
                chinese: true,
            });
        }
        changes
    }

    fn maybe_checkpoint(&mut self) -> io::Result<()> {
        if self.checkpoint_every > 0 && self.since_checkpoint >= self.checkpoint_every {
            write!(
                self.w,
                "checkpoint\nprogress checkpoint after commit {}\n",
                self.commit_no
            )?;
            self.since_checkpoint = 0;
        }
        Ok(())
    }
}

fn tmp_maintenance<W: Write>(ctx: &mut Ctx<'_, W>, changes: &mut Vec<Change>) {
    // Delete the most recent live scratch file half the time...
    if ctx.rng.below(2) == 0 {
        if let Some(&slot) = ctx.tmp_live.last() {
            changes.push(Change::Delete(tmp_path(slot)));
            ctx.tmp_live.pop();
        }
    }
    // ...and create a new one half the time.
    if ctx.rng.below(2) == 0 {
        let slot = ctx.rng.below(TMP_SLOTS);
        if !ctx.tmp_live.contains(&slot) {
            ctx.tmp_live.push(slot);
            changes.push(Change::Write {
                path: tmp_path(slot),
                chinese: false,
            });
        }
    }
}

fn pool_path(i: u64) -> String {
    format!(
        "src/module_{:02}/file_{:03}.txt",
        i % POOL_MODULES,
        i / POOL_MODULES
    )
}

fn zh_doc_path(slot: u64) -> String {
    format!("docs/说明/变更_{:04}.md", slot)
}

fn tmp_path(slot: u64) -> String {
    format!("tmp/scratch_{:04}.log", slot)
}

fn write_data(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writeln!(w, "data {}", bytes.len())?;
    w.write_all(bytes)?;
    w.write_all(b"\n")
}

#[allow(clippy::too_many_arguments)]
fn run_segment<W: Write>(
    ctx: &mut Ctx<'_, W>,
    seg: u64,
    feat_count: u64,
    main_count: u64,
    branches: u64,
    main_tip: &mut u64,
) -> io::Result<()> {
    let bname = format!("feat-{}", seg % branches);
    // Feature branch work: the first commit forks from the current main tip.
    let mut feat_tip = 0;
    for i in 0..feat_count {
        let changes = ctx.pick_changes();
        let from = if i == 0 { Some(*main_tip) } else { None };
        let msg = if i == 0 {
            format!("fork {bname}: begin feature work (commit {})", ctx.commit_no)
        } else {
            format!("{bname}: update {} files", changes.len())
        };
        feat_tip = ctx.commit(&format!("refs/heads/{bname}"), from, None, &msg, &changes)?;
        ctx.maybe_checkpoint()?;
    }
    // Independent work on main.
    for _ in 0..main_count {
        let mut changes = ctx.pick_changes();
        tmp_maintenance(ctx, &mut changes);
        let msg = format!("main: update {} files (segment {seg})", changes.len());
        *main_tip = ctx.commit("refs/heads/main", None, None, &msg, &changes)?;
        ctx.maybe_checkpoint()?;
    }
    // Merge the feature branch back into main.
    if feat_count > 0 {
        let changes = ctx.pick_changes();
        let msg = format!(
            "merge {bname} into main (segment {seg})\n\nTopology: one merge per ~{SEGMENT} commits.\n"
        );
        *main_tip = ctx.commit(
            "refs/heads/main",
            Some(*main_tip),
            Some(feat_tip),
            &msg,
            &changes,
        )?;
        ctx.merges += 1;
        ctx.branch_forks += 1;
        ctx.maybe_checkpoint()?;
    }
    Ok(())
}

fn write_stream<W: Write>(w: &mut W, cfg: &Config) -> io::Result<Stats> {
    let mut ctx = Ctx {
        w,
        rng: Rng::new(cfg.seed),
        mark: 0,
        ts: BASE_TS,
        commit_no: 0,
        merges: 0,
        branch_forks: 0,
        zh_docs: 0,
        tmp_live: Vec::new(),
        checkpoint_every: cfg.checkpoint_every,
        since_checkpoint: 0,
    };

    // Root commit seeds a handful of pool files.
    let root_changes: Vec<Change> = (0..8)
        .map(|i| Change::Write {
            path: pool_path(i),
            chinese: i % 3 == 0,
        })
        .collect();
    let mut main_tip = ctx.commit(
        "refs/heads/main",
        None,
        None,
        "initial: seed source tree\n\nGenerated by bench-gen for Bosk Phase 0 benchmark fixtures.\n",
        &root_changes,
    )?;
    ctx.maybe_checkpoint()?;

    let remaining = cfg.commits.saturating_sub(1);
    let full = remaining / SEGMENT;
    let rem = remaining % SEGMENT;
    let mut seg = 0;
    while seg < full {
        run_segment(&mut ctx, seg, SEG_FEAT, SEG_MAIN, cfg.branches, &mut main_tip)?;
        seg += 1;
    }
    if rem >= 4 {
        // Mini segment: (rem - 2) feature commits + 1 main commit + 1 merge.
        run_segment(&mut ctx, seg, rem - 2, 1, cfg.branches, &mut main_tip)?;
    } else if rem > 0 {
        for _ in 0..rem {
            let mut changes = ctx.pick_changes();
            tmp_maintenance(&mut ctx, &mut changes);
            let msg = format!("main: update {} files (tail)", changes.len());
            let _ = ctx.commit("refs/heads/main", None, None, &msg, &changes)?;
            ctx.maybe_checkpoint()?;
        }
    }

    ctx.w.write_all(b"done\n")?;
    Ok(Stats {
        commits: ctx.commit_no,
        merges: ctx.merges,
        branch_forks: ctx.branch_forks,
    })
}
