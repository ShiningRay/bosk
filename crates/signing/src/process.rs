//! Subprocess helpers (argv arrays only, never shell strings).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::SigningError;

/// Captured subprocess output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) success: bool,
}

impl CommandOutput {
    pub(crate) fn combined(&self) -> String {
        combine_output(&self.stdout, &self.stderr)
    }
}

pub(crate) fn combine_output(stdout: &str, stderr: &str) -> String {
    if stdout.is_empty() {
        return stderr.to_owned();
    }
    if stderr.is_empty() {
        return stdout.to_owned();
    }
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(stdout);
    if !stdout.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(stderr);
    combined
}

pub(crate) fn first_nonempty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

pub(crate) fn run_command(
    program: &str,
    args: &[String],
    context: &'static str,
    stdin_data: Option<&str>,
    env: &[(String, String)],
    current_dir: Option<&Path>,
) -> Result<CommandOutput, SigningError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_data.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    for (key, value) in env {
        command.env(key, value);
    }
    if let Some(dir) = current_dir {
        command.current_dir(dir);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SigningError::ToolNotFound {
                program: program.to_owned(),
                context,
            }
        } else {
            SigningError::Io {
                context,
                path: None,
                message: format!("failed to spawn `{program}`: {error}"),
            }
        }
    })?;
    if let Some(data) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        // A broken pipe is reported through the child's exit status instead.
        let _ = stdin.write_all(data.as_bytes());
    }
    let output = child.wait_with_output().map_err(|error| SigningError::Io {
        context,
        path: None,
        message: format!("failed to wait for `{program}`: {error}"),
    })?;
    Ok(CommandOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code(),
        success: output.status.success(),
    })
}

pub(crate) fn run_git(
    repo: Option<&Path>,
    config_overrides: &[String],
    args: &[String],
    context: &'static str,
) -> Result<CommandOutput, SigningError> {
    run_git_with_env(repo, config_overrides, args, context, &[])
}

pub(crate) fn run_git_with_env(
    repo: Option<&Path>,
    config_overrides: &[String],
    args: &[String],
    context: &'static str,
    extra_env: &[(String, String)],
) -> Result<CommandOutput, SigningError> {
    let mut git_args = Vec::new();
    if let Some(repo) = repo {
        git_args.push("-C".to_owned());
        git_args.push(repo.to_string_lossy().into_owned());
    }
    git_args.extend(config_overrides.iter().cloned());
    git_args.extend(args.iter().cloned());
    let mut env = vec![
        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        ("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()),
        ("LC_ALL".to_owned(), "C".to_owned()),
    ];
    env.extend(extra_env.iter().cloned());
    run_command("git", &git_args, context, None, &env, None)
}

pub(crate) fn command_failed(
    context: &'static str,
    program: &str,
    args: &[String],
    output: &CommandOutput,
) -> SigningError {
    let detail = first_nonempty_line(&output.stderr)
        .or_else(|| first_nonempty_line(&output.stdout))
        .unwrap_or("no output")
        .to_owned();
    SigningError::CommandFailed {
        context,
        program: program.to_owned(),
        args: args.to_vec(),
        exit_code: output.exit_code,
        message: detail,
    }
}

/// Find an executable on `PATH` (plus `.exe` on Windows).
pub(crate) fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{program}.exe"));
            if is_file(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}
