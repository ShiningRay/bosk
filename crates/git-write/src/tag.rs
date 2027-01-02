//! tag 写路径：创建（轻量 / 附注）/ 删除 / 推送 / 删除远端 tag / 列出。
//!
//! 所有操作经系统 `git` CLI 子进程执行，argv 数组传参，绝不拼 shell 字符串；
//! 子进程固定 `GIT_TERMINAL_PROMPT=0`、`GIT_EDITOR=true`。永不传递 `--force` /
//! `-f` / `+` refspec；附注 tag 永不进入编辑器（消息为空即拒绝）。

use std::path::Path;
use std::time::Instant;

use git_engine::{Oid, WriteError, WriteErrorKind, WriteEvent, WriteOutcome};

use crate::engine::GitCliWriteEngine;
use crate::error::TagError;
use crate::git;

/// `git for-each-ref refs/tags --format=...` 的 NUL 分隔格式。
const TAG_FORMAT: &str = concat!(
    "%(refname)%00",
    "%(refname:short)%00",
    "%(objecttype)%00",
    "%(objectname)%00",
    "%(*objectname)%00",
    "%(taggername)%00",
    "%(taggeremail)%00",
    "%(taggerdate:unix)",
);

/// 创建 tag 请求。
///
/// - 轻量 tag：`annotate = false`、`message = None` →
///   `git -C <repo> tag <name> [<target>]`；
/// - 附注 tag：`annotate = true`、`message = Some(非空)` →
///   `git -C <repo> tag -a <name> -m <message> [<target>]`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTagRequest {
    /// tag 名（不含 `refs/tags/` 前缀）。
    pub name: String,
    /// 目标提交 oid；`None` 表示当前 `HEAD`。
    pub target: Option<Oid>,
    /// `true` → 附注 tag（`-a`）；`false` → 轻量 tag。
    pub annotate: bool,
    /// 附注 tag 消息（`-m <message>`）；轻量 tag 必须为 `None`。消息不能为空/
    /// 全空白或含 NUL；换行原样作为单个 argv 元素传入。
    pub message: Option<String>,
    /// `true` → 签名附注 tag（`-s`，取代 `-a`）；必须同时 `annotate = true`
    /// 且有非空消息。签名失败不降级为未签名 tag。
    pub sign: bool,
}

impl CreateTagRequest {
    /// 轻量 tag 请求（指向当前 HEAD）。
    pub fn lightweight(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            target: None,
            annotate: false,
            message: None,
            sign: false,
        }
    }

    /// 附注 tag 请求（指向当前 HEAD）。
    pub fn annotated(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            target: None,
            annotate: true,
            message: Some(message.into()),
            sign: false,
        }
    }

    /// 指定目标提交 oid。
    pub fn with_target(mut self, target: Oid) -> Self {
        self.target = Some(target);
        self
    }

    /// 设置是否附注。
    pub fn with_annotate(mut self, annotate: bool) -> Self {
        self.annotate = annotate;
        self
    }

    /// 设置消息。
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// 设置是否签名附注 tag（`-s`）；需配合 `annotate = true` 使用。
    pub fn with_sign(mut self, sign: bool) -> Self {
        self.sign = sign;
        self
    }
}

/// `list_tags` 返回的 tag 条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    /// 短名（如 `v1.0.0`）。
    pub name: String,
    /// 完整引用名（`refs/tags/v1.0.0`）。
    pub refname: String,
    /// tag ref 指向的对象 oid：附注 tag 为 tag 对象 oid，轻量 tag 为目标提交 oid。
    pub oid: String,
    /// 对象类型（`tag` / `commit` / ...）。
    pub object_type: String,
    /// 是否附注 tag（`object_type == "tag"`）。
    pub annotated: bool,
    /// 附注 tag 解引用后的目标对象 oid（peeled，`%(*objectname)`）；轻量 tag
    /// 为 `None`（其 `oid` 本身即目标提交）。
    pub peeled_oid: Option<String>,
    /// 附注 tag 的 tagger 姓名；轻量 tag 为 `None`。
    pub tagger_name: Option<String>,
    /// 附注 tag 的 tagger 邮箱（已去掉尖括号）；轻量 tag 为 `None`。
    pub tagger_email: Option<String>,
    /// 附注 tag 的 tagger 时间（Unix 秒）；轻量 tag 为 `None`。
    pub tagger_time: Option<i64>,
}

impl TagEntry {
    /// tag 最终指向的目标对象 oid：附注 tag 取 `peeled_oid`，轻量 tag 取 `oid`。
    pub fn target_oid(&self) -> Option<&str> {
        if self.annotated {
            self.peeled_oid.as_deref()
        } else {
            Some(self.oid.as_str())
        }
    }
}

/// 创建 tag 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagOutcome {
    /// tag 短名。
    pub name: String,
    /// 完整引用名（`refs/tags/<name>`）。
    pub refname: String,
    /// tag ref 指向的对象 oid（附注 tag 为新 tag 对象；轻量 tag 为目标提交）。
    pub oid: String,
    /// 附注 tag 解引用后的目标对象 oid；轻量 tag 为 `None`。
    pub peeled_oid: Option<String>,
    /// 是否附注 tag。
    pub annotated: bool,
    /// `git tag` stdout（成功时通常为空）。
    pub stdout: String,
}

/// 删除本地 tag 成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDeleteOutcome {
    /// 被删除的 tag 名。
    pub name: String,
    /// `git tag -d` stdout（如 `Deleted tag 'v1' (was 76f8619)`）。
    pub stdout: String,
}

impl GitCliWriteEngine {
    /// `git -C <repo> tag [-a <name> -m <message>] <name> [<target>]` 的精确 argv。
    ///
    /// 纯函数：不做参数校验（执行时由 [`Self::create_tag`] 在 spawn 前校验）。
    pub fn create_tag_argv(&self, request: &CreateTagRequest) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "tag");
        if request.annotate || request.sign {
            if request.sign {
                argv.extend(signing::tag_sign_args(true));
            } else {
                argv.push("-a".to_owned());
            }
            argv.push(request.name.clone());
            if let Some(message) = &request.message {
                argv.push("-m".to_owned());
                argv.push(message.clone());
            }
        } else {
            argv.push(request.name.clone());
        }
        if let Some(target) = &request.target {
            argv.push(target.to_string());
        }
        argv
    }

    /// `git -C <repo> tag [-a <name> -F <message_file>] <name> [<target>]` 的精确
    /// argv（`WriteOp::Tag` 的 message_file 路径）。
    pub fn create_tag_file_argv(
        &self,
        name: &str,
        target: Option<&Oid>,
        annotate: bool,
        message_file: Option<&Path>,
    ) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "tag");
        if annotate {
            argv.push("-a".to_owned());
            argv.push(name.to_owned());
            if let Some(message_file) = message_file {
                argv.push("-F".to_owned());
                argv.push(message_file.to_string_lossy().into_owned());
            }
        } else {
            argv.push(name.to_owned());
        }
        if let Some(target) = target {
            argv.push(target.to_string());
        }
        argv
    }

    /// `git -C <repo> tag -d <name>` 的精确 argv。
    pub fn delete_tag_argv(&self, name: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "tag");
        argv.push("-d".to_owned());
        argv.push(name.to_owned());
        argv
    }

    /// `git -C <repo> push <remote> <name>` 的精确 argv（永不 force）。
    pub fn push_tag_argv(&self, remote: &str, name: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "push");
        argv.push(remote.to_owned());
        argv.push(name.to_owned());
        argv
    }

    /// `git -C <repo> push <remote> --delete refs/tags/<name>` 的精确 argv
    /// （显式删除远端 tag，永不 force）。
    pub fn delete_remote_tag_argv(&self, remote: &str, name: &str) -> Vec<String> {
        let mut argv = git::base_argv(self.repo(), "push");
        argv.push(remote.to_owned());
        argv.push("--delete".to_owned());
        argv.push(format!("refs/tags/{name}"));
        argv
    }

    /// 创建轻量或附注 tag。
    ///
    /// 预检（spawn 前）：tag 名合法性（空 / 前导 `-` / 控制字符 /
    /// `git check-ref-format refs/tags/<name>`）；附注 tag 必须有非空消息；
    /// 轻量 tag 不得带消息。同名 tag 已存在返回 [`TagError::AlreadyExists`]，
    /// 不覆盖、永不 force。
    pub fn create_tag(&self, request: CreateTagRequest) -> Result<TagOutcome, TagError> {
        self.execute_create_tag_message(request, &mut |_| {})
    }

    pub(crate) fn execute_create_tag_message(
        &self,
        request: CreateTagRequest,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<TagOutcome, TagError> {
        validate_create_request(self.repo(), &request)?;
        let argv = self.create_tag_argv(&request);
        let annotate = request.annotate;
        self.execute_tag_create(&argv, &request.name, annotate, on_event)
    }

    pub(crate) fn execute_create_tag_file(
        &self,
        name: &str,
        target: Option<Oid>,
        annotate: bool,
        message_file: Option<&Path>,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<TagOutcome, TagError> {
        validate_tag_name(self.repo(), name)?;
        if annotate {
            match message_file {
                Some(path) => validate_message_file(path, name)?,
                None => {
                    return Err(TagError::EmptyMessage {
                        name: name.to_owned(),
                    });
                }
            }
        } else if message_file.is_some() {
            return Err(argument_failure(
                "tag create",
                format!("lightweight tag '{name}' must not include a message_file"),
            ));
        }
        let argv = self.create_tag_file_argv(name, target.as_ref(), annotate, message_file);
        self.execute_tag_create(&argv, name, annotate, on_event)
    }

    /// 列出全部 tag（`git for-each-ref refs/tags --sort=refname --format=...`）。
    pub fn list_tags(&self) -> Result<Vec<TagEntry>, TagError> {
        let format = format!("--format={TAG_FORMAT}");
        let capture = git::run_git_in(
            self.repo(),
            &["for-each-ref", "--sort=refname", &format, "refs/tags"],
        )
        .map_err(|error| spawn_failure("tag list", error))?;
        if !capture.success {
            return Err(capture_failure("tag list", &capture));
        }
        parse_tag_entries(&capture.stdout).map_err(|detail| {
            failed_from_write_error(WriteError {
                kind: WriteErrorKind::Other,
                context: "tag list",
                message: format!("failed to parse git for-each-ref output: {detail}"),
                lock_conflict: false,
                hook_rejected: None,
                exit_code: capture.exit_code,
                stderr: capture.stderr,
            })
        })
    }

    /// 删除本地 tag（`git tag -d <name>`）；不存在返回 [`TagError::NotFound`]。
    pub fn delete_tag(&self, name: &str) -> Result<TagDeleteOutcome, TagError> {
        validate_tag_name(self.repo(), name)?;
        crate::safety::preflight_write(self.repo(), "tag delete")
            .map_err(failed_from_write_error)?;
        let argv = self.delete_tag_argv(name);
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure("tag delete", error))?;
        if !output.success {
            return Err(classify_tag_delete_failure(name, &output));
        }
        Ok(TagDeleteOutcome {
            name: name.to_owned(),
            stdout: output.stdout,
        })
    }

    /// 推送本地 tag 到远端：`git push <remote> <name>`（显式调用，绝不 force）。
    pub fn push_tag(&self, remote: &str, name: &str) -> Result<WriteOutcome, TagError> {
        validate_remote(remote, "tag push")?;
        validate_tag_name(self.repo(), name)?;
        crate::safety::preflight_write(self.repo(), "tag push").map_err(failed_from_write_error)?;
        let argv = self.push_tag_argv(remote, name);
        let output =
            git::run_write_command(&argv).map_err(|error| spawn_failure("tag push", error))?;
        if !output.success {
            return Err(classify_tag_push_failure(remote, name, &output));
        }
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    /// 显式删除远端 tag：`git push <remote> --delete refs/tags/<name>`（绝不 force）。
    ///
    /// 远端不存在该 tag 时 git 仅打印 warning 并退出 0，本方法按幂等成功返回。
    pub fn delete_remote_tag(&self, remote: &str, name: &str) -> Result<WriteOutcome, TagError> {
        validate_remote(remote, "remote tag delete")?;
        validate_tag_name(self.repo(), name)?;
        crate::safety::preflight_write(self.repo(), "remote tag delete")
            .map_err(failed_from_write_error)?;
        let argv = self.delete_remote_tag_argv(remote, name);
        let output = git::run_write_command(&argv)
            .map_err(|error| spawn_failure("remote tag delete", error))?;
        if !output.success {
            return Err(classify_remote_delete_failure(remote, name, &output));
        }
        Ok(WriteOutcome {
            new_head: None,
            stdout: output.stdout,
        })
    }

    fn execute_tag_create(
        &self,
        argv: &[String],
        name: &str,
        annotate: bool,
        on_event: &mut dyn FnMut(WriteEvent),
    ) -> Result<TagOutcome, TagError> {
        crate::safety::preflight_write(self.repo(), "tag create")
            .map_err(failed_from_write_error)?;
        on_event(WriteEvent::Command {
            argv: argv.to_vec(),
        });
        let started = Instant::now();
        let output =
            git::run_write_command(argv).map_err(|error| spawn_failure("tag create", error))?;
        if !output.success {
            return Err(classify_tag_create_failure(name, &output));
        }
        let outcome = self.read_tag_outcome(name, annotate, output.stdout)?;
        on_event(WriteEvent::CommandDone {
            argv: argv.to_vec(),
            elapsed_ms: started.elapsed().as_millis(),
        });
        Ok(outcome)
    }

    fn read_tag_outcome(
        &self,
        name: &str,
        annotate: bool,
        stdout: String,
    ) -> Result<TagOutcome, TagError> {
        let refname = format!("refs/tags/{name}");
        let oid = read_ref_oid(self.repo(), &refname)?;
        let peeled_oid = if annotate {
            Some(read_ref_oid(self.repo(), &format!("{refname}^{{}}"))?)
        } else {
            None
        };
        Ok(TagOutcome {
            name: name.to_owned(),
            refname,
            oid,
            peeled_oid,
            annotated: annotate,
            stdout,
        })
    }
}

fn validate_create_request(repo: &Path, request: &CreateTagRequest) -> Result<(), TagError> {
    validate_tag_name(repo, &request.name)?;
    if request.sign && !request.annotate {
        return Err(TagError::SignedTagRequiresAnnotation {
            name: request.name.clone(),
        });
    }
    if request.annotate {
        match request.message.as_deref() {
            None => {
                return Err(TagError::EmptyMessage {
                    name: request.name.clone(),
                });
            }
            Some(message) => {
                if message.contains('\0') {
                    return Err(argument_failure(
                        "tag create",
                        format!(
                            "annotated tag '{}' message must not contain NUL",
                            request.name
                        ),
                    ));
                }
                if message.trim().is_empty() {
                    return Err(TagError::EmptyMessage {
                        name: request.name.clone(),
                    });
                }
            }
        }
    } else if request.message.is_some() {
        return Err(argument_failure(
            "tag create",
            format!(
                "lightweight tag '{}' must not include a message",
                request.name
            ),
        ));
    }
    Ok(())
}

fn validate_tag_name(repo: &Path, name: &str) -> Result<(), TagError> {
    if name.is_empty() {
        return Err(TagError::InvalidName {
            name: name.to_owned(),
            reason: "tag name must not be empty".to_owned(),
            stderr: String::new(),
        });
    }
    if name.starts_with('-') {
        return Err(TagError::InvalidName {
            name: name.to_owned(),
            reason: "tag name must not start with '-' (option injection)".to_owned(),
            stderr: String::new(),
        });
    }
    if name.contains('\0') || name.contains('\n') || name.contains('\r') {
        return Err(TagError::InvalidName {
            name: name.to_owned(),
            reason: "tag name must not contain NUL or newline characters".to_owned(),
            stderr: String::new(),
        });
    }
    let refname = format!("refs/tags/{name}");
    let capture = git::run_git_in(repo, &["check-ref-format", &refname])
        .map_err(|error| spawn_failure("tag name validation", error))?;
    if !capture.success {
        let detail = git::combine_output(&capture.stdout, &capture.stderr);
        if capture.exit_code != Some(1) && !detail.trim().is_empty() {
            return Err(capture_failure("tag name validation", &capture));
        }
        let reason = if detail.trim().is_empty() {
            format!("git check-ref-format rejected {refname}")
        } else {
            format!("git check-ref-format rejected {refname}: {}", detail.trim())
        };
        return Err(TagError::InvalidName {
            name: name.to_owned(),
            reason,
            stderr: capture.stderr,
        });
    }
    Ok(())
}

fn validate_message_file(path: &Path, name: &str) -> Result<(), TagError> {
    let bytes = std::fs::read(path).map_err(|error| {
        argument_failure(
            "tag create",
            format!(
                "annotated tag '{name}' message file {} cannot be read: {error}",
                path.display()
            ),
        )
    })?;
    if String::from_utf8_lossy(&bytes).trim().is_empty() {
        return Err(TagError::EmptyMessage {
            name: name.to_owned(),
        });
    }
    Ok(())
}

fn validate_remote(remote: &str, context: &'static str) -> Result<(), TagError> {
    if remote.trim().is_empty() {
        return Err(argument_failure(context, "remote must not be empty"));
    }
    if remote.starts_with('-') {
        return Err(argument_failure(
            context,
            format!("invalid remote {remote:?}: must not start with '-'"),
        ));
    }
    if remote.contains('\0') {
        return Err(argument_failure(
            context,
            format!("invalid remote {remote:?}: must not contain NUL"),
        ));
    }
    Ok(())
}

fn parse_tag_entries(raw: &str) -> Result<Vec<TagEntry>, String> {
    let mut entries = Vec::new();
    for (line_no, line) in raw.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        if fields.len() != 8 {
            return Err(format!(
                "line {}: expected 8 NUL-separated fields, got {}",
                line_no + 1,
                fields.len()
            ));
        }
        let refname = fields[0].trim();
        let name = fields[1].trim();
        let object_type = fields[2].trim();
        let oid = fields[3].trim();
        if refname.is_empty() || name.is_empty() || oid.is_empty() {
            return Err(format!("line {}: missing refname/name/oid", line_no + 1));
        }
        if object_type.is_empty() {
            return Err(format!("line {}: missing object type", line_no + 1));
        }
        let annotated = object_type == "tag";
        let peeled_oid = optional_field(fields[4]);
        let tagger_name = optional_field(fields[5]);
        let tagger_email = optional_field(fields[6]).map(|email| {
            email
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        });
        let tagger_time =
            match fields[7].trim() {
                "" => None,
                raw_time => Some(raw_time.parse::<i64>().map_err(|_| {
                    format!("line {}: invalid tagger time {raw_time:?}", line_no + 1)
                })?),
            };
        entries.push(TagEntry {
            name: name.to_owned(),
            refname: refname.to_owned(),
            oid: oid.to_owned(),
            object_type: object_type.to_owned(),
            annotated,
            peeled_oid,
            tagger_name,
            tagger_email,
            tagger_time,
        });
    }
    Ok(entries)
}

fn optional_field(raw: &str) -> Option<String> {
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_owned())
    }
}

fn read_ref_oid(repo: &Path, revision: &str) -> Result<String, TagError> {
    let capture = git::run_git_in(repo, &["rev-parse", "--verify", revision])
        .map_err(|error| spawn_failure("tag read-back", error))?;
    if !capture.success {
        let summary = git::first_nonempty_line(&capture.stderr)
            .or_else(|| git::first_nonempty_line(&capture.stdout))
            .unwrap_or("no output");
        return Err(failed_from_write_error(WriteError {
            kind: WriteErrorKind::Other,
            context: "tag create read-back",
            message: format!(
                "tag may have been created but reading {revision} failed{}: {summary}",
                exit_suffix(capture.exit_code)
            ),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr,
        }));
    }
    let oid = capture.stdout.trim();
    if oid.is_empty() {
        return Err(failed_from_write_error(WriteError {
            kind: WriteErrorKind::Other,
            context: "tag create read-back",
            message: format!("git rev-parse --verify {revision} returned empty output"),
            lock_conflict: false,
            hook_rejected: None,
            exit_code: capture.exit_code,
            stderr: capture.stderr,
        }));
    }
    Ok(oid.to_owned())
}

fn spawn_failure(context: &'static str, error: std::io::Error) -> TagError {
    failed_from_write_error(WriteError {
        kind: WriteErrorKind::Spawn,
        context,
        message: format!("failed to spawn git: {error}"),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    })
}

fn argument_failure(context: &'static str, message: impl Into<String>) -> TagError {
    failed_from_write_error(WriteError {
        kind: WriteErrorKind::Precondition,
        context,
        message: message.into(),
        lock_conflict: false,
        hook_rejected: None,
        exit_code: None,
        stderr: String::new(),
    })
}

fn failed_from_write_error(error: WriteError) -> TagError {
    TagError::Failed {
        error: Box::new(error),
    }
}

fn capture_failure(context: &'static str, capture: &git::GitCapture) -> TagError {
    let lower = format!("{}\n{}", capture.stderr, capture.stdout).to_ascii_lowercase();
    let lock = git::is_lock_conflict(&lower);
    let permission = !lock && git::is_permission_failure(&lower);
    let kind = if lock {
        WriteErrorKind::LockConflict
    } else {
        WriteErrorKind::Other
    };
    let summary = git::first_nonempty_line(&capture.stderr)
        .or_else(|| git::first_nonempty_line(&capture.stdout))
        .unwrap_or("no output");
    let hint = if lock {
        git::lock_conflict_hint(git::extract_lock_path(&capture.stdout, &capture.stderr).as_deref())
    } else if permission {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    failed_from_write_error(WriteError {
        kind,
        context,
        message: format!(
            "git {context} failed{}: {summary}{hint}",
            exit_suffix(capture.exit_code)
        ),
        lock_conflict: lock,
        hook_rejected: None,
        exit_code: capture.exit_code,
        stderr: capture.stderr.clone(),
    })
}

fn failure_summary(output: &git::WriteCommandOutput) -> String {
    git::first_nonempty_line(&output.stderr)
        .or_else(|| git::first_nonempty_line(&output.stdout))
        .unwrap_or("no output")
        .to_owned()
}

fn combined_lower(output: &git::WriteCommandOutput) -> String {
    format!("{}\n{}", output.stderr, output.stdout).to_ascii_lowercase()
}

fn failed_from_output(
    context: &'static str,
    kind: WriteErrorKind,
    label: &str,
    output: &git::WriteCommandOutput,
) -> TagError {
    let lower = combined_lower(output);
    let hint = if kind == WriteErrorKind::LockConflict {
        git::lock_conflict_hint(git::extract_lock_path(&output.stdout, &output.stderr).as_deref())
    } else if git::is_permission_failure(&lower) {
        git::permission_hint().to_owned()
    } else {
        String::new()
    };
    failed_from_write_error(WriteError {
        kind,
        context,
        message: format!(
            "git {label} failed{}: {}{hint}",
            exit_suffix(output.exit_code),
            failure_summary(output)
        ),
        lock_conflict: kind == WriteErrorKind::LockConflict,
        hook_rejected: None,
        exit_code: output.exit_code,
        stderr: output.stderr.clone(),
    })
}

fn classify_tag_create_failure(name: &str, output: &git::WriteCommandOutput) -> TagError {
    let lower = combined_lower(output);
    if git::is_lock_conflict(&lower) {
        return failed_from_output(
            "tag create",
            WriteErrorKind::LockConflict,
            &format!("tag create '{name}'"),
            output,
        );
    }
    if git::is_permission_failure(&lower) {
        return failed_from_output(
            "tag create",
            WriteErrorKind::Other,
            &format!("tag create '{name}'"),
            output,
        );
    }
    if let Some(signing_kind) =
        signing::classify_signing_failure(&format!("{}\n{}", output.stderr, output.stdout))
    {
        let error = git::signing_write_error(
            "tag signing",
            output.exit_code,
            &output.stderr,
            signing_kind,
        );
        return TagError::SigningFailed {
            kind: signing_kind,
            name: name.to_owned(),
            error: Box::new(error),
        };
    }
    if lower.contains("already exists") {
        return TagError::AlreadyExists {
            name: name.to_owned(),
            stderr: output.stderr.clone(),
        };
    }
    if lower.contains("not a valid tag name") {
        return TagError::InvalidName {
            name: name.to_owned(),
            reason: "git rejected tag name".to_owned(),
            stderr: output.stderr.clone(),
        };
    }
    let precondition = [
        "failed to resolve",
        "not a valid object name",
        "nonexistent object",
        "bad object type",
        "not a valid object",
        "invalid reference",
        "not a valid ref",
        "no tag message",
        "empty message",
        "could not read",
        "failed to write tag",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    let kind = if precondition {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Other
    };
    failed_from_output("tag create", kind, &format!("tag create '{name}'"), output)
}

fn classify_tag_delete_failure(name: &str, output: &git::WriteCommandOutput) -> TagError {
    let lower = combined_lower(output);
    if git::is_lock_conflict(&lower) {
        return failed_from_output(
            "tag delete",
            WriteErrorKind::LockConflict,
            &format!("tag -d '{name}'"),
            output,
        );
    }
    if git::is_permission_failure(&lower) {
        return failed_from_output(
            "tag delete",
            WriteErrorKind::Other,
            &format!("tag -d '{name}'"),
            output,
        );
    }
    if lower.contains("not found") || lower.contains("not a valid tag name") {
        return TagError::NotFound {
            name: name.to_owned(),
            stderr: output.stderr.clone(),
        };
    }
    failed_from_output(
        "tag delete",
        WriteErrorKind::Precondition,
        &format!("tag -d '{name}'"),
        output,
    )
}

fn classify_tag_push_failure(
    remote: &str,
    name: &str,
    output: &git::WriteCommandOutput,
) -> TagError {
    let lower = combined_lower(output);
    if git::is_lock_conflict(&lower) {
        return failed_from_output(
            "tag push",
            WriteErrorKind::LockConflict,
            &format!("push of tag '{name}' to '{remote}'"),
            output,
        );
    }
    if git::is_permission_failure(&lower) {
        return failed_from_output(
            "tag push",
            WriteErrorKind::Other,
            &format!("push of tag '{name}' to '{remote}'"),
            output,
        );
    }
    if (lower.contains("src refspec") && lower.contains("does not match any"))
        || lower.contains("not found")
        || lower.contains("no such")
    {
        return TagError::NotFound {
            name: name.to_owned(),
            stderr: output.stderr.clone(),
        };
    }
    failed_from_output(
        "tag push",
        WriteErrorKind::Remote,
        &format!("push of tag '{name}' to '{remote}'"),
        output,
    )
}

fn classify_remote_delete_failure(
    remote: &str,
    name: &str,
    output: &git::WriteCommandOutput,
) -> TagError {
    let lower = combined_lower(output);
    if git::is_lock_conflict(&lower) {
        return failed_from_output(
            "remote tag delete",
            WriteErrorKind::LockConflict,
            &format!("delete of remote tag '{name}' on '{remote}'"),
            output,
        );
    }
    if git::is_permission_failure(&lower) {
        return failed_from_output(
            "remote tag delete",
            WriteErrorKind::Other,
            &format!("delete of remote tag '{name}' on '{remote}'"),
            output,
        );
    }
    let kind = if lower.contains("remote ref does not exist")
        || lower.contains("unable to delete")
        || lower.contains("not found")
    {
        WriteErrorKind::Precondition
    } else {
        WriteErrorKind::Remote
    };
    failed_from_output(
        "remote tag delete",
        kind,
        &format!("delete of remote tag '{name}' on '{remote}'"),
        output,
    )
}

fn exit_suffix(exit_code: Option<i32>) -> String {
    exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lightweight_and_annotated_tag_entries() {
        let raw = concat!(
            "refs/tags/v0.1\0v0.1\0commit\0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0\0\0\0\n",
            "refs/tags/v1.0\0v1.0\0tag\0bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\0cccccccccccccccccccccccccccccccccccccccc\0Bosk Tester\0<tester@example.com>\0 1700000000\n",
        );
        let entries = parse_tag_entries(raw).expect("valid tags");
        assert_eq!(entries.len(), 2);
        let lightweight = &entries[0];
        assert_eq!(lightweight.name, "v0.1");
        assert_eq!(lightweight.refname, "refs/tags/v0.1");
        assert_eq!(lightweight.object_type, "commit");
        assert!(!lightweight.annotated);
        assert_eq!(lightweight.peeled_oid, None);
        assert_eq!(lightweight.tagger_name, None);
        assert_eq!(lightweight.tagger_email, None);
        assert_eq!(lightweight.tagger_time, None);
        assert_eq!(lightweight.target_oid(), Some(&*lightweight.oid));
        let annotated = &entries[1];
        assert_eq!(annotated.name, "v1.0");
        assert!(annotated.annotated);
        assert_eq!(
            annotated.peeled_oid.as_deref(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
        assert_eq!(annotated.tagger_name.as_deref(), Some("Bosk Tester"));
        assert_eq!(
            annotated.tagger_email.as_deref(),
            Some("tester@example.com")
        );
        assert_eq!(annotated.tagger_time, Some(1_700_000_000));
        assert_eq!(
            annotated.target_oid(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );
    }

    #[test]
    fn empty_tag_list_parses_to_empty_vec() {
        assert!(parse_tag_entries("").expect("empty").is_empty());
    }

    #[test]
    fn malformed_tag_list_is_rejected() {
        assert!(parse_tag_entries("refs/tags/v1\0v1\0commit").is_err());
        assert!(
            parse_tag_entries(
                "refs/tags/v1\0v1\0tag\0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0\0\0\0bad-time\n"
            )
            .is_err()
        );
    }
}
