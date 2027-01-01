//! bench-gen — synthetic benchmark fixture generator for Bosk Phase 0.
//!
//! Two subcommands, both driven purely by `git` CLI subprocesses:
//!   * `gen-repo`  streams a synthetic history (linear + fork/merge topology,
//!     roughly one merge per 50 commits) into `git fast-import`.
//!   * `gen-dirty` builds a repository whose working tree holds N files with
//!     ~10% modified and ~5% untracked entries.

mod args;
mod content;
mod gen_dirty;
mod gen_repo;
mod gitcli;
mod rng;

fn print_help() {
    println!(
        "bench-gen — synthetic benchmark fixture generator for Bosk Phase 0\n\
         \n\
         USAGE:\n\
           bench-gen gen-repo --commits N --out DIR [--branches M] [--seed S] [--checkpoint-every K]\n\
               Synthetic repository via `git fast-import`: linear history plus\n\
               fork/merge topology, one merge per ~50 commits. Each commit\n\
               touches 3-8 files, some with Chinese content.\n\
               Defaults: --branches 4, --seed 42, checkpoints disabled.\n\
         \n\
           bench-gen gen-dirty --files N --out DIR [--seed S]\n\
               Git repository in DIR with N files (~10% modified,\n\
               ~5% untracked). Defaults: --files 50000, --seed 42.\n"
    );
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("gen-repo") => gen_repo::run(&argv[1..]),
        Some("gen-dirty") => gen_dirty::run(&argv[1..]),
        None | Some("-h" | "--help" | "help") => print_help(),
        Some(other) => {
            eprintln!("error: unknown subcommand `{other}` (expected gen-repo or gen-dirty)");
            std::process::exit(2);
        }
    }
}
