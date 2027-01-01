//! Thin wrappers around git CLI subprocess invocations.

use std::io;
use std::path::Path;
use std::process::Command;

/// Run `git <args>` inside `dir`, inheriting stdio, and require success.
pub fn git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let status = Command::new("git").args(args).current_dir(dir).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`git {}` failed with {status}",
            args.join(" ")
        )))
    }
}
