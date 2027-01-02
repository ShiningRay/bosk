//! Subprocess helpers (argv arrays only, never shell strings).

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::LfsError;
use crate::usage::LfsOptions;

/// Captured subprocess output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) success: bool,
}

pub(crate) fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Run `git [-C <repo>] <args>` with argv arrays.
pub(crate) fn run_git(
    options: &LfsOptions,
    repo: Option<&Path>,
    args: &[String],
    context: &'static str,
) -> Result<CommandOutput, LfsError> {
    let mut git_args: Vec<OsString> = Vec::new();
    if let Some(repo) = repo {
        git_args.push(OsString::from("-C"));
        git_args.push(repo.as_os_str().to_os_string());
    }
    git_args.extend(args.iter().map(OsString::from));

    let program_display = options.git_program.to_string_lossy().into_owned();
    let mut command = Command::new(&options.git_program);
    command
        .args(&git_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C");
    for (key, value) in &options.env {
        command.env(key, value);
    }
    let child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            LfsError::NotInstalled {
                program: program_display.clone(),
                message: error.to_string(),
            }
        } else {
            LfsError::Io {
                context,
                path: None,
                message: format!("failed to spawn `{program_display}`: {error}"),
            }
        }
    })?;
    // `stdin` is null, so `wait_with_output` cannot block on a prompt.
    let output = child.wait_with_output().map_err(|error| LfsError::Io {
        context,
        path: None,
        message: format!("failed to wait for `{program_display}`: {error}"),
    })?;
    Ok(CommandOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code(),
        success: output.status.success(),
    })
}
