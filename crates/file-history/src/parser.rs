//! `git log --format=... --name-status` 流式解析器。
//!
//! 约定输出（每条记录）：
//! ```text
//! \x1e<oid>\x1f<author>\x1f<author_time>\x1f<committer_time>\x1f<subject>\n
//! \n
//! <status>[\t<path>]\n                  （A/M/D/T/U/X）
//! <status>\t<old_path>\t<new_path>\n    （R<score>/C<score>）
//! ```
//!
//! - 每条提交以 ASCII RS（`0x1e`）开头；字段以 US（`0x1f`）分隔，`subject`
//!   作为最后一个字段可包含进一步的分隔符而不被截断（`splitn(5)`）。
//! - 空行忽略；`--name-status` 的状态行归属于最近的提交头。
//! - 路径若以 `"` 开头结尾则按 git 的 C 风格引号规则解码（`\t`、`\n`、`\ooo`
//!   等）；普通路径按 UTF-8 宽松解码。`-c core.quotepath=false` 已关闭非 ASCII
//!   路径的八进制转义，因此中文路径直接是 UTF-8。
//! - 一个提交若没有任何状态行（例如默认 diff 输出被抑制的合并提交——本 crate
//!   的 argv 传了 `--diff-merges=first-parent` 以避免这种情况），仍会产出
//!   [`FileChangeStatus::Unknown`] 的记录而不是丢弃提交。同一提交有多条状态行时
//!   保留第一条（单路径 + `--follow` 下 git 每个提交只输出一条）。

use crate::error::{FileHistoryError, FileHistoryErrorKind};
use crate::model::{FileChangeStatus, FileCommit};

/// 记录起始符（ASCII RS）。
const RS: u8 = 0x1e;

/// 字段分隔符（ASCII US）。
const US: u8 = 0x1f;

pub(crate) struct LogParser {
    pending: Option<PendingCommit>,
    commits: Vec<FileCommit>,
}

impl LogParser {
    pub(crate) fn new() -> Self {
        Self {
            pending: None,
            commits: Vec::new(),
        }
    }

    /// 喂入一行（已去掉行尾 LF）。
    pub(crate) fn feed_line(&mut self, raw: &[u8]) -> Result<(), FileHistoryError> {
        if let Some(header) = raw.strip_prefix(&[RS]) {
            self.finish_pending();
            self.pending = Some(PendingCommit::parse_header(header)?);
            return Ok(());
        }
        if raw.is_empty() {
            return Ok(());
        }
        // 状态行不可能是带引号的路径整体结尾以外的 CR；git 输出为 LF，
        // 容忍 CRLF 传输时去掉行尾 CR（含 CR 的路径会被 git 加引号转义）。
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let entry = parse_status_line(line)?;
        let Some(pending) = self.pending.as_mut() else {
            return Err(malformed("status line without a preceding commit header"));
        };
        if pending.entry.is_none() {
            pending.entry = Some(entry);
        }
        Ok(())
    }

    fn finish_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.commits.push(pending.into_commit());
        }
    }

    /// 结束解析并返回按输出顺序排列的提交记录。
    pub(crate) fn finish(mut self) -> Result<Vec<FileCommit>, FileHistoryError> {
        self.finish_pending();
        Ok(self.commits)
    }
}

struct PendingCommit {
    header: CommitHeader,
    entry: Option<FileEntry>,
}

struct CommitHeader {
    oid: String,
    author: String,
    author_time: i64,
    committer_time: Option<i64>,
    subject: String,
}

struct FileEntry {
    status: FileChangeStatus,
    old_path: Option<String>,
    new_path: Option<String>,
}

impl PendingCommit {
    fn parse_header(bytes: &[u8]) -> Result<Self, FileHistoryError> {
        let mut fields = bytes.splitn(5, |byte| *byte == US);
        let (Some(oid), Some(author), Some(author_time), Some(committer_time), Some(subject)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(malformed(
                "commit record must contain 5 US-separated fields",
            ));
        };
        let oid =
            std::str::from_utf8(oid).map_err(|_| malformed("commit oid is not valid UTF-8"))?;
        if !is_oid(oid) {
            return Err(malformed(format!("invalid commit oid: {oid}")));
        }
        let author_time = parse_timestamp(author_time, "author_time")?;
        let committer_time = if committer_time.is_empty() {
            None
        } else {
            Some(parse_timestamp(committer_time, "committer_time")?)
        };
        Ok(Self {
            header: CommitHeader {
                oid: oid.to_owned(),
                author: String::from_utf8_lossy(author).into_owned(),
                author_time,
                committer_time,
                subject: String::from_utf8_lossy(subject).into_owned(),
            },
            entry: None,
        })
    }

    fn into_commit(self) -> FileCommit {
        let CommitHeader {
            oid,
            author,
            author_time,
            committer_time,
            subject,
        } = self.header;
        let (status, old_path, new_path) = match self.entry {
            Some(FileEntry {
                status,
                old_path,
                new_path,
            }) => (status, old_path, new_path),
            None => (FileChangeStatus::Unknown, None, None),
        };
        FileCommit {
            oid,
            author,
            author_time,
            committer_time,
            subject,
            status,
            old_path,
            new_path,
        }
    }
}

fn parse_status_line(line: &[u8]) -> Result<FileEntry, FileHistoryError> {
    let tab = line
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| malformed("status line missing tab separator"))?;
    let token = &line[..tab];
    let Some((&letter, score)) = token.split_first() else {
        return Err(malformed("empty status token"));
    };
    if !letter.is_ascii_uppercase() {
        return Err(malformed(format!(
            "invalid status code '{}'",
            char::from(letter)
        )));
    }
    if !score.iter().all(|byte| byte.is_ascii_digit()) {
        return Err(malformed("status score must be ASCII digits"));
    }
    let fields: Vec<&[u8]> = line[tab + 1..].split(|byte| *byte == b'\t').collect();
    let status = FileChangeStatus::from_code(char::from(letter));
    if status.has_source_path() {
        if fields.len() != 2 {
            return Err(malformed(format!(
                "rename/copy status requires old and new paths, got {} field(s)",
                fields.len()
            )));
        }
        let old_path = decode_path(fields[0])?;
        let new_path = decode_path(fields[1])?;
        Ok(FileEntry {
            status,
            old_path: Some(old_path),
            new_path: Some(new_path),
        })
    } else {
        if fields.len() != 1 {
            return Err(malformed(format!(
                "status '{letter}' requires exactly one path, got {} field(s)",
                fields.len()
            )));
        }
        let path = decode_path(fields[0])?;
        if status == FileChangeStatus::Deleted {
            Ok(FileEntry {
                status,
                old_path: Some(path),
                new_path: None,
            })
        } else {
            Ok(FileEntry {
                status,
                old_path: None,
                new_path: Some(path),
            })
        }
    }
}

fn decode_path(raw: &[u8]) -> Result<String, FileHistoryError> {
    if raw.is_empty() {
        return Err(malformed("empty path in status line"));
    }
    if raw.len() >= 2 && raw.first() == Some(&b'"') && raw.last() == Some(&b'"') {
        decode_quoted_path(&raw[1..raw.len() - 1])
    } else {
        Ok(String::from_utf8_lossy(raw).into_owned())
    }
}

/// 解码 git 的 C 风格引号路径（去掉外层引号后的内容）。
fn decode_quoted_path(inner: &[u8]) -> Result<String, FileHistoryError> {
    let mut out = Vec::with_capacity(inner.len());
    let mut index = 0;
    while index < inner.len() {
        let byte = inner[index];
        if byte != b'\\' {
            out.push(byte);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&escaped) = inner.get(index) else {
            return Err(malformed("unterminated escape in quoted path"));
        };
        match escaped {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b't' => out.push(b'\t'),
            b'n' => out.push(b'\n'),
            b'v' => out.push(0x0b),
            b'f' => out.push(0x0c),
            b'r' => out.push(b'\r'),
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'0'..=b'7' => {
                let Some(digit1) = inner.get(index + 1) else {
                    return Err(malformed("truncated octal escape in quoted path"));
                };
                let Some(digit2) = inner.get(index + 2) else {
                    return Err(malformed("truncated octal escape in quoted path"));
                };
                if !(b'0'..=b'7').contains(digit1) || !(b'0'..=b'7').contains(digit2) {
                    return Err(malformed("invalid octal escape in quoted path"));
                }
                let value = (escaped - b'0') * 64 + (digit1 - b'0') * 8 + (digit2 - b'0');
                out.push(value);
                index += 2;
            }
            other => {
                return Err(malformed(format!(
                    "unsupported escape '\\{}' in quoted path",
                    char::from(other)
                )));
            }
        }
        index += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn parse_timestamp(bytes: &[u8], field: &'static str) -> Result<i64, FileHistoryError> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| malformed(format!("{field} is not valid UTF-8")))?;
    text.parse::<i64>()
        .map_err(|_| malformed(format!("invalid {field}: {text}")))
}

fn is_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn malformed(message: impl Into<String>) -> FileHistoryError {
    FileHistoryError::new(
        FileHistoryErrorKind::MalformedOutput,
        "parse git log output",
        message,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID_A: &str = "1111111111111111111111111111111111111111";
    const OID_B: &str = "2222222222222222222222222222222222222222";

    fn header(oid: &str, subject: &str) -> Vec<u8> {
        let mut line = vec![RS];
        line.extend_from_slice(
            format!("{oid}\x1fAlice Zhang\x1f1700000000\x1f1700000060\x1f{subject}").as_bytes(),
        );
        line
    }

    #[test]
    fn parses_all_status_codes_and_orders_newest_first() {
        let mut parser = LogParser::new();
        let inputs: Vec<Vec<u8>> = vec![
            header(OID_A, "feat: first"),
            Vec::new(),
            b"A\tdocs/guide.md".to_vec(),
            header(OID_B, "refactor: rename and copy"),
            Vec::new(),
            b"R077\tdocs/old name.md\tdocs/new name.md".to_vec(),
            header(OID_A, "copy"),
            b"C100\tdocs/guide.md\tdocs/copy.md".to_vec(),
            header(OID_A, "delete"),
            b"D\tdocs/gone.md".to_vec(),
            header(OID_A, "type change"),
            b"T\tdocs/link".to_vec(),
            header(OID_A, "unmerged"),
            b"U\tdocs/conflict.txt".to_vec(),
            header(OID_A, "unknown"),
            b"X\tdocs/other".to_vec(),
        ];
        for line in inputs {
            parser.feed_line(&line).expect("parse line");
        }
        let commits = parser.finish().expect("finish");
        assert_eq!(commits.len(), 7);

        let added = &commits[0];
        assert_eq!(added.oid, OID_A);
        assert_eq!(added.author, "Alice Zhang");
        assert_eq!(added.author_time, 1_700_000_000);
        assert_eq!(added.committer_time, Some(1_700_000_060));
        assert_eq!(added.subject, "feat: first");
        assert_eq!(added.status, FileChangeStatus::Added);
        assert_eq!(added.old_path, None);
        assert_eq!(added.new_path.as_deref(), Some("docs/guide.md"));

        let renamed = &commits[1];
        assert_eq!(renamed.oid, OID_B);
        assert_eq!(renamed.status, FileChangeStatus::Renamed);
        assert_eq!(renamed.old_path.as_deref(), Some("docs/old name.md"));
        assert_eq!(renamed.new_path.as_deref(), Some("docs/new name.md"));

        let copied = &commits[2];
        assert_eq!(copied.status, FileChangeStatus::Copied);
        assert_eq!(copied.old_path.as_deref(), Some("docs/guide.md"));
        assert_eq!(copied.new_path.as_deref(), Some("docs/copy.md"));

        let deleted = &commits[3];
        assert_eq!(deleted.status, FileChangeStatus::Deleted);
        assert_eq!(deleted.old_path.as_deref(), Some("docs/gone.md"));
        assert_eq!(deleted.new_path, None);

        assert_eq!(commits[4].status, FileChangeStatus::TypeChanged);
        assert_eq!(commits[5].status, FileChangeStatus::Unmerged);
        assert_eq!(commits[6].status, FileChangeStatus::Unknown);
        assert_eq!(commits[6].new_path.as_deref(), Some("docs/other"));
        assert_eq!(FileChangeStatus::Modified.code(), 'M');
        assert_eq!(FileChangeStatus::from_code('D'), FileChangeStatus::Deleted);
        assert_eq!(FileChangeStatus::from_code('?'), FileChangeStatus::Unknown);
    }

    #[test]
    fn header_without_status_lines_yields_unknown_commit() {
        let mut parser = LogParser::new();
        parser
            .feed_line(&header(OID_A, "merge commit"))
            .expect("header");
        let commits = parser.finish().expect("finish");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].status, FileChangeStatus::Unknown);
        assert_eq!(commits[0].old_path, None);
        assert_eq!(commits[0].new_path, None);
    }

    #[test]
    fn decodes_c_quoted_paths_and_sha256_oids() {
        let oid = "a".repeat(64);
        let mut parser = LogParser::new();
        parser
            .feed_line(&header(&oid, "quote \" and utf8"))
            .expect("header");
        parser
            .feed_line(b"R100\t\"old\\tname\\n\\346\\226\\207\"\t\"new \\\"quoted\\\" name\"")
            .expect("rename");
        let commits = parser.finish().expect("finish");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].oid, oid);
        assert_eq!(commits[0].subject, "quote \" and utf8");
        assert_eq!(commits[0].old_path.as_deref(), Some("old\tname\n文"));
        assert_eq!(commits[0].new_path.as_deref(), Some("new \"quoted\" name"));

        // 非转义的中文路径（core.quotepath=false 输出）。
        let mut parser = LogParser::new();
        parser
            .feed_line(&header(OID_A, "utf8 path"))
            .expect("header");
        parser
            .feed_line("M\t文档/中文 文件.md".as_bytes())
            .expect("utf8 path line");
        let commits = parser.finish().expect("finish");
        assert_eq!(commits[0].new_path.as_deref(), Some("文档/中文 文件.md"));
    }

    #[test]
    fn rejects_malformed_records() {
        let mut parser = LogParser::new();
        let err = parser
            .feed_line(b"A\torphan.txt")
            .expect_err("orphan status");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        let err = parser
            .feed_line(b"\x1fonly-four\x1f1\x1f2")
            .expect_err("short header");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        let err = parser
            .feed_line(&header("not-an-oid", "bad oid"))
            .expect_err("bad oid");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        let err = parser
            .feed_line(b"\x1e1111111111111111111111111111111111111111\x1fA\x1fnope\x1f2\x1fs")
            .expect_err("bad timestamp");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        parser.feed_line(&header(OID_A, "x")).expect("header");
        let err = parser
            .feed_line(b"R100\tmissing-new")
            .expect_err("rename one path");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        parser.feed_line(&header(OID_A, "x")).expect("header");
        let err = parser.feed_line(b"M\t").expect_err("empty path");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        parser.feed_line(&header(OID_A, "x")).expect("header");
        let err = parser
            .feed_line(b"M\t\"bad\\q\"")
            .expect_err("unsupported quoted escape");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);

        let mut parser = LogParser::new();
        parser.feed_line(&header(OID_A, "x")).expect("header");
        let err = parser
            .feed_line(b"M\t\"bad\\12\"")
            .expect_err("invalid octal escape");
        assert_eq!(err.kind, FileHistoryErrorKind::MalformedOutput);
    }
}
