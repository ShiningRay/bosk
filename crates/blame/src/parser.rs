//! `git blame --line-porcelain` 流式状态机解析器。
//!
//! `--line-porcelain` 每行重复提交头与元数据，条目结构为：
//! ```text
//! <oid> <orig_line> <final_line> [<num_lines>]
//! author <name>
//! author-mail <<email>>
//! author-time <unix-seconds>
//! author-tz <+hhmm>
//! committer <name>
//! committer-mail <<email>>
//! committer-time <unix-seconds>
//! committer-tz <+hhmm>
//! summary <subject>
//! boundary
//! previous <oid> <filename>
//! filename <path>
//! \t<content bytes>
//! ```
//!
//! 第 4 个字段 `num_lines` 只在部分行出现（实测 git 2.55 的分组首行有、后续
//! 行省略），因此 3 或 4 个字段都接受。未知元数据键被忽略以保持向前兼容。

use std::collections::HashMap;

use crate::error::{BlameError, BlameErrorKind};
use crate::model::{BlameCommit, BlameLine, PreviousCommit};

pub(crate) struct PorcelainParser {
    pending: Option<PendingEntry>,
    commits: HashMap<String, BlameCommit>,
    lines: Vec<BlameLine>,
}

impl PorcelainParser {
    pub(crate) fn new() -> Self {
        Self {
            pending: None,
            commits: HashMap::new(),
            lines: Vec::new(),
        }
    }

    /// 喂入一行（已去掉行尾 LF；内容行的 `\r` 保留）。
    pub(crate) fn feed_line(&mut self, raw: &[u8]) -> Result<(), BlameError> {
        if let Some(content) = raw.strip_prefix(b"\t") {
            let pending = self
                .pending
                .take()
                .ok_or_else(|| malformed("content line without a preceding header"))?;
            if content.contains(&0) {
                return Err(BlameError::binary());
            }
            let final_line = pending.final_line;
            let orig_line = pending.orig_line;
            let commit = pending.into_commit()?;
            let line = BlameLine {
                final_line,
                oid: commit.oid.clone(),
                author: commit.author.clone(),
                author_mail: commit.author_mail.clone(),
                author_time: commit.author_time,
                summary: commit.summary.clone(),
                orig_line,
                content: String::from_utf8_lossy(content).into_owned(),
            };
            self.commits.entry(commit.oid.clone()).or_insert(commit);
            self.lines.push(line);
            return Ok(());
        }

        // 协议行（header/metadata）不应含 CR；容忍 CRLF 传输。
        let protocol = raw.strip_suffix(b"\r").unwrap_or(raw);
        if protocol.is_empty() {
            return Ok(());
        }
        if let Some(pending) = self.pending.as_mut() {
            pending.apply_metadata(protocol)?;
        } else {
            self.pending = Some(PendingEntry::parse_header(protocol)?);
        }
        Ok(())
    }

    /// 结束解析：若停在“有 header/metadata 但缺内容行”的截断状态则报错。
    pub(crate) fn finish(
        self,
    ) -> Result<(Vec<BlameLine>, HashMap<String, BlameCommit>), BlameError> {
        if self.pending.is_some() {
            return Err(malformed(
                "truncated entry: header/metadata without content line",
            ));
        }
        Ok((self.lines, self.commits))
    }
}

struct PendingEntry {
    oid: String,
    orig_line: u32,
    final_line: u32,
    author: Option<String>,
    author_mail: Option<String>,
    author_time: Option<i64>,
    author_tz: Option<String>,
    committer: Option<String>,
    committer_mail: Option<String>,
    committer_time: Option<i64>,
    committer_tz: Option<String>,
    summary: Option<String>,
    filename: Option<String>,
    boundary: bool,
    previous: Option<PreviousCommit>,
}

impl PendingEntry {
    fn parse_header(raw: &[u8]) -> Result<Self, BlameError> {
        let text =
            std::str::from_utf8(raw).map_err(|_| malformed("header line is not valid UTF-8"))?;
        let mut parts = text.split_ascii_whitespace();
        let oid = parts.next().ok_or_else(|| malformed("empty header line"))?;
        let orig = parts
            .next()
            .ok_or_else(|| malformed("header missing original line number"))?;
        let final_line = parts
            .next()
            .ok_or_else(|| malformed("header missing final line number"))?;
        if let Some(num_lines) = parts.next() {
            num_lines
                .parse::<u32>()
                .map_err(|_| malformed("header has invalid num_lines"))?;
        }
        if parts.next().is_some() {
            return Err(malformed("header has too many fields"));
        }
        if !is_oid(oid) {
            return Err(malformed(format!("header has invalid commit oid: {oid}")));
        }
        let orig_line = orig
            .parse::<u32>()
            .map_err(|_| malformed("header has invalid original line number"))?;
        let final_line = final_line
            .parse::<u32>()
            .map_err(|_| malformed("header has invalid final line number"))?;
        if orig_line == 0 || final_line == 0 {
            return Err(malformed("line numbers are 1-based and must be >= 1"));
        }
        Ok(Self {
            oid: oid.to_owned(),
            orig_line,
            final_line,
            author: None,
            author_mail: None,
            author_time: None,
            author_tz: None,
            committer: None,
            committer_mail: None,
            committer_time: None,
            committer_tz: None,
            summary: None,
            filename: None,
            boundary: false,
            previous: None,
        })
    }

    fn apply_metadata(&mut self, raw: &[u8]) -> Result<(), BlameError> {
        if raw == b"boundary" {
            self.boundary = true;
            return Ok(());
        }
        let Some(space) = raw.iter().position(|byte| *byte == b' ') else {
            // 未知 bare 标志（如未来新增的标记）忽略。
            return Ok(());
        };
        let key = &raw[..space];
        let value = String::from_utf8_lossy(&raw[space + 1..]).into_owned();
        match key {
            b"author" => self.author = Some(value),
            b"author-mail" => self.author_mail = parse_mail(&value),
            b"author-time" => self.author_time = Some(parse_timestamp(&value, "author-time")?),
            b"author-tz" => self.author_tz = Some(value),
            b"committer" => self.committer = Some(value),
            b"committer-mail" => self.committer_mail = parse_mail(&value),
            b"committer-time" => {
                self.committer_time = Some(parse_timestamp(&value, "committer-time")?);
            }
            b"committer-tz" => self.committer_tz = Some(value),
            b"summary" => self.summary = Some(value),
            b"filename" => self.filename = Some(value),
            b"previous" => self.previous = Some(parse_previous(&value)?),
            b"boundary" => self.boundary = !value.eq_ignore_ascii_case("false"),
            _ => {}
        }
        Ok(())
    }

    fn into_commit(self) -> Result<BlameCommit, BlameError> {
        let author = self
            .author
            .ok_or_else(|| malformed("entry missing author"))?;
        let author_time = self
            .author_time
            .ok_or_else(|| malformed("entry missing author-time"))?;
        let summary = self
            .summary
            .ok_or_else(|| malformed("entry missing summary"))?;
        Ok(BlameCommit {
            oid: self.oid,
            author,
            author_mail: self.author_mail,
            author_time,
            author_tz: self.author_tz,
            committer: self.committer,
            committer_mail: self.committer_mail,
            committer_time: self.committer_time,
            committer_tz: self.committer_tz,
            summary,
            filename: self.filename,
            boundary: self.boundary,
            previous: self.previous,
        })
    }
}

fn parse_timestamp(value: &str, field: &'static str) -> Result<i64, BlameError> {
    value
        .parse::<i64>()
        .map_err(|_| malformed(format!("invalid {field} value: {value}")))
}

fn parse_mail(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

fn parse_previous(value: &str) -> Result<PreviousCommit, BlameError> {
    let mut parts = value.splitn(2, ' ');
    let oid = parts.next().unwrap_or("");
    if !is_oid(oid) {
        return Err(malformed(format!(
            "invalid previous oid in porcelain metadata: {oid}"
        )));
    }
    let filename = parts
        .next()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Ok(PreviousCommit {
        oid: oid.to_owned(),
        filename,
    })
}

fn is_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn malformed(message: impl Into<String>) -> BlameError {
    BlameError::new(
        BlameErrorKind::MalformedOutput,
        "parse git blame output",
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID_A: &str = "1111111111111111111111111111111111111111";
    const OID_B: &str = "2222222222222222222222222222222222222222";

    fn feed_all(parser: &mut PorcelainParser, lines: &[&[u8]]) -> Result<(), BlameError> {
        for line in lines {
            parser.feed_line(line)?;
        }
        Ok(())
    }

    #[test]
    fn parses_three_and_four_field_headers_and_metadata() {
        let mut parser = PorcelainParser::new();
        let header_a = format!("{OID_A} 1 1 2");
        let header_b = format!("{OID_B} 2 2");
        let entries = [
            header_a.as_bytes(),
            b"author Alice Zhang",
            b"author-mail <alice@example.com>",
            b"author-time 1700000000",
            b"author-tz +0800",
            b"committer Alice Zhang",
            b"committer-mail <alice@example.com>",
            b"committer-time 1700000060",
            b"committer-tz +0800",
            b"summary feat: first line",
            b"boundary",
            b"filename src/demo.rs",
            b"\tfn main() {\r",
            header_b.as_bytes(),
            b"author Bob Stone",
            b"author-mail <bob@example.com>",
            b"author-time 1700000120",
            b"author-tz -0500",
            b"summary fix: second line",
            b"previous 1111111111111111111111111111111111111111 src/old name.rs",
            b"filename src/demo.rs",
            b"\t\tlet x = 1;",
            header_a.as_bytes(),
            b"author Alice Zhang",
            b"author-time 1700000000",
            b"summary feat: first line",
            b"encoding UTF-8",
            b"\t",
        ];
        feed_all(&mut parser, &entries).expect("parse");
        let (lines, commits) = parser.finish().expect("finish");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].final_line, 1);
        assert_eq!(lines[0].orig_line, 1);
        assert_eq!(lines[0].oid, OID_A);
        assert_eq!(lines[0].author, "Alice Zhang");
        assert_eq!(lines[0].author_mail.as_deref(), Some("alice@example.com"));
        assert_eq!(lines[0].author_time, 1_700_000_000);
        assert_eq!(lines[0].summary, "feat: first line");
        assert_eq!(lines[0].content, "fn main() {\r");
        assert_eq!(lines[1].content, "\tlet x = 1;");
        assert_eq!(lines[2].content, "");

        let commit_a = commits.get(OID_A).expect("commit A");
        assert_eq!(commit_a.author, "Alice Zhang");
        assert_eq!(commit_a.author_tz.as_deref(), Some("+0800"));
        assert_eq!(commit_a.committer.as_deref(), Some("Alice Zhang"));
        assert_eq!(commit_a.committer_time, Some(1_700_000_060));
        assert!(commit_a.boundary);
        assert_eq!(commit_a.filename.as_deref(), Some("src/demo.rs"));

        let commit_b = commits.get(OID_B).expect("commit B");
        assert_eq!(commit_b.author, "Bob Stone");
        assert!(!commit_b.boundary);
        let previous = commit_b.previous.as_ref().expect("previous");
        assert_eq!(previous.oid, OID_A);
        assert_eq!(previous.filename.as_deref(), Some("src/old name.rs"));
    }

    #[test]
    fn rejects_nul_content_as_binary() {
        let mut parser = PorcelainParser::new();
        let header = format!("{OID_A} 1 1 1");
        parser.feed_line(header.as_bytes()).expect("header");
        parser.feed_line(b"author A").expect("author");
        parser.feed_line(b"author-time 1").expect("time");
        parser.feed_line(b"summary s").expect("summary");
        let err = parser.feed_line(b"\tbin\0ary").expect_err("binary");
        assert_eq!(err.kind, BlameErrorKind::BinaryFile);
    }

    #[test]
    fn rejects_malformed_and_truncated_entries() {
        let mut parser = PorcelainParser::new();
        let err = parser.feed_line(b"\torphan content").expect_err("orphan");
        assert_eq!(err.kind, BlameErrorKind::MalformedOutput);

        let mut parser = PorcelainParser::new();
        parser.feed_line(b"not-an-oid 1 1").expect_err("bad header");

        let mut parser = PorcelainParser::new();
        let header = format!("{OID_A} 1 1 1");
        parser.feed_line(header.as_bytes()).expect("header");
        parser.feed_line(b"author A").expect("author");
        parser.feed_line(b"author-time 1").expect("time");
        parser.feed_line(b"summary s").expect("summary");
        let err = parser.finish().expect_err("truncated");
        assert_eq!(err.kind, BlameErrorKind::MalformedOutput);

        let mut parser = PorcelainParser::new();
        parser.feed_line(header.as_bytes()).expect("header");
        parser.feed_line(b"author A").expect("author");
        parser
            .feed_line(b"author-time nope")
            .expect_err("bad timestamp");
    }

    #[test]
    fn accepts_sha256_oids_and_strips_optional_angle_brackets() {
        let oid = "a".repeat(64);
        let mut parser = PorcelainParser::new();
        parser
            .feed_line(format!("{oid} 1 1").as_bytes())
            .expect("header");
        parser.feed_line(b"author A").expect("author");
        parser
            .feed_line(b"author-mail alice@example.com")
            .expect("mail");
        parser.feed_line(b"author-time 42").expect("time");
        parser.feed_line(b"summary s").expect("summary");
        parser.feed_line(b"\ttext").expect("content");
        let (lines, commits) = parser.finish().expect("finish");
        assert_eq!(lines[0].oid, oid);
        assert_eq!(lines[0].author_mail.as_deref(), Some("alice@example.com"));
        assert_eq!(commits.len(), 1);
    }

    #[test]
    #[ignore = "manual performance benchmark; run with --release --ignored --nocapture"]
    fn bench_parse_real_porcelain_12k() {
        use std::fs;
        use std::hint::black_box;
        use std::process::Command;
        use std::time::Instant;

        let root = std::env::temp_dir().join(format!(
            "bosk-blame-parse-bench-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("create repo");
        let run_git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        run_git(&["init", "-q"]);
        run_git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        run_git(&["config", "user.name", "Parser Bench"]);
        run_git(&["config", "user.email", "parser@bosk.local"]);
        run_git(&["config", "core.autocrlf", "false"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        let mut content = String::new();
        for index in 1..=12_000 {
            content.push_str(&format!("line {index:05} {}\n", "x".repeat(30)));
        }
        fs::write(repo.join("big.txt"), &content).expect("write 12k fixture");
        run_git(&["add", "-A"]);
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["commit", "-q", "-m", "feat: add 12k file"])
            .env("GIT_AUTHOR_NAME", "Alice Zhang")
            .env("GIT_AUTHOR_EMAIL", "alice@example.com")
            .env("GIT_COMMITTER_NAME", "Alice Zhang")
            .env("GIT_COMMITTER_EMAIL", "alice@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .expect("spawn git commit");
        assert!(
            output.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let porcelain = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["blame", "--line-porcelain", "--", "big.txt"])
            .output()
            .expect("spawn git blame");
        assert!(
            porcelain.status.success(),
            "git blame failed: {}",
            String::from_utf8_lossy(&porcelain.stderr)
        );
        let lines: Vec<&[u8]> = porcelain.stdout.split(|byte| *byte == b'\n').collect();
        let input_bytes = porcelain.stdout.len();
        let mut samples = Vec::with_capacity(20);
        for _ in 0..20 {
            let started = Instant::now();
            let mut parser = PorcelainParser::new();
            for line in &lines {
                parser.feed_line(line).expect("parse real porcelain");
            }
            let (parsed, commits) = parser.finish().expect("finish parse");
            let elapsed = started.elapsed();
            assert_eq!(parsed.len(), 12_000);
            assert_eq!(commits.len(), 1);
            black_box(parsed);
            black_box(commits);
            samples.push(elapsed);
        }
        samples.sort_unstable();
        let median = samples[samples.len() / 2];
        let min = samples[0];
        let max = samples[samples.len() - 1];
        eprintln!(
            "parse-only real porcelain: input_bytes={input_bytes} lines=12000 entries=12000 \
             median={:.3} ms min={:.3} ms max={:.3} ms ({:.0} lines/s)",
            median.as_secs_f64() * 1000.0,
            min.as_secs_f64() * 1000.0,
            max.as_secs_f64() * 1000.0,
            12_000.0 / median.as_secs_f64()
        );
        let _ = fs::remove_dir_all(&root);
    }
}
