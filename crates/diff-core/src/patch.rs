//! Unified diff / patch 解析器。
//!
//! 把 `git diff` / `git format-patch` 风格的 unified diff 文本解析为
//! [`FilePatch`] 列表。覆盖：
//! - 文件段（`diff --git` 头、`index`、`---`/`+++`、rename/copy/mode 摘要行）；
//! - hunk（`@@ -a[,b] +c[,d] @@ section`）与逐行的旧/新行号映射；
//! - `\ No newline at end of file`（标记挂到前一行 [`PatchLine::no_newline`]）；
//! - CRLF：`\r` 属于行内容的一部分，解析后保留在 [`PatchLine::content`]；
//! - CJK / 超长行：内容按 UTF-8 文本保存，不做任何宽度断言；
//! - git 对非 ASCII / 含空格路径的 C 风格引号（`"a/\346\226\207"`）解码。

use std::fmt;

/// 单行变更类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// 上下文行（旧新两边都有）。
    Context,
    /// 新增行（只在新文件）。
    Addition,
    /// 删除行（只在旧文件）。
    Deletion,
}

/// patch 中的一行。
#[derive(Debug, Clone)]
pub struct PatchLine {
    pub kind: LineKind,
    /// 旧文件 1-based 行号（新增行为 `None`）。
    pub old_lineno: Option<u32>,
    /// 新文件 1-based 行号（删除行为 `None`）。
    pub new_lineno: Option<u32>,
    /// 行内容，不含结尾换行；CRLF 文件的 `\r` 保留在内。
    pub content: String,
    /// 该行后跟着 `\ No newline at end of file`（文件末行无换行）。
    pub no_newline: bool,
}

/// 一个 hunk（`@@` 块）。
#[derive(Debug, Clone)]
pub struct Hunk {
    /// 旧文件起始行号（纯插入时为 0，语义是「插在第 0 行之后」）。
    pub old_start: u32,
    pub old_count: u32,
    /// 新文件起始行号（纯删除时可能比 old_start 小 1 且 count 为 0）。
    pub new_start: u32,
    pub new_count: u32,
    /// `@@ ... @@` 之后的函数/节名上下文（git 会给出，可为空）。
    pub section: Option<String>,
    pub lines: Vec<PatchLine>,
}

/// 一个文件的 patch 段。
#[derive(Debug, Clone)]
pub struct FilePatch {
    /// 旧路径（`--- a/<path>`；`/dev/null` 即新文件时为 `None`）。
    pub old_path: Option<String>,
    /// 新路径（`+++ b/<path>`；`/dev/null` 即删除时为 `None`）。
    pub new_path: Option<String>,
    pub is_new_file: bool,
    pub is_deleted: bool,
    /// 文件是否被重命名（`rename from` / `rename to`）。
    pub is_rename: bool,
    /// `new file mode` 的八进制值（如 0o100644）；新文件时存在。
    pub new_file_mode: Option<u32>,
    /// 旧文件模式（`old mode` / `deleted file mode` / `index` 行）。
    pub old_mode: Option<u32>,
    /// 新文件模式（`new mode` / `new file mode` / `index` 行）。
    pub new_mode: Option<u32>,
    /// 重命名相似度百分比（`similarity index N%`）。
    pub similarity: Option<u32>,
    /// 二进制文件（无文本 hunk，暂存引擎不支持，UI 应提示）。
    pub is_binary: bool,
    pub hunks: Vec<Hunk>,
}

impl FilePatch {
    /// `git apply` 语义里的目标路径（新路径优先，删除时退回旧路径）。
    pub fn target_path(&self) -> Option<&str> {
        self.new_path.as_deref().or(self.old_path.as_deref())
    }

    /// 源路径（旧路径优先，新文件时退回新路径）。
    pub fn source_path(&self) -> Option<&str> {
        self.old_path.as_deref().or(self.new_path.as_deref())
    }

    /// 文件模式是否发生变化（两侧模式都已知且不同）。
    pub fn has_mode_change(&self) -> bool {
        matches!((self.old_mode, self.new_mode), (Some(old), Some(new)) if old != new)
    }

    /// 是否只有文件级元数据变化（无文本 hunk）：新建/删除/重命名/改模式。
    pub fn is_metadata_only(&self) -> bool {
        self.hunks.is_empty()
            && (self.is_new_file
                || self.is_deleted
                || self.is_rename
                || self.has_mode_change())
    }
}

/// 解析错误。
#[derive(Debug)]
pub enum ParseError {
    /// hunk 头声明的行数与实际行数不符。
    HunkCountMismatch {
        header_line: usize,
        declared: (u32, u32),
        actual: (u32, u32),
    },
    /// hunk 体内出现了不属于 unified diff 的行。
    UnexpectedBodyLine { line_no: usize, line: String },
    /// `diff --git` 段缺少 `---`/`+++` 且无法从头部解析出路径。
    MissingPaths { line_no: usize },
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::HunkCountMismatch {
                header_line,
                declared,
                actual,
            } => write!(
                f,
                "line {header_line}: hunk header counts {declared:?} != actual {actual:?}"
            ),
            ParseError::UnexpectedBodyLine { line_no, line } => {
                write!(f, "line {line_no}: unexpected line in hunk body: {line:?}")
            }
            ParseError::MissingPaths { line_no } => {
                write!(f, "line {line_no}: cannot determine file paths")
            }
        }
    }
}

impl std::error::Error for ParseError {}

/// 解析一段（可含多个文件段）unified diff。
pub fn parse_patch(input: &str) -> Result<Vec<FilePatch>, ParseError> {
    let lines: Vec<&str> = input.split('\n').collect();
    let mut files = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].starts_with("diff --git ") {
            let (file, next) = parse_file_section(&lines, i)?;
            files.push(file);
            i = next;
        } else {
            // 跳过文件段之间的杂项（如 format-patch 的邮件头）。
            i += 1;
        }
    }
    Ok(files)
}

/// 从 `lines[start]`（必为 `diff --git ` 行）开始解析一个文件段，
/// 返回该文件段与下一个待读取下标。
fn parse_file_section(lines: &[&str], start: usize) -> Result<(FilePatch, usize), ParseError> {
    let mut i = start + 1;
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut is_new_file = false;
    let mut is_deleted = false;
    let mut is_rename = false;
    let mut new_file_mode: Option<u32> = None;
    let mut old_mode: Option<u32> = None;
    let mut new_mode: Option<u32> = None;
    let mut similarity: Option<u32> = None;
    let mut is_binary = false;
    let mut hunks = Vec::new();

    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("diff --git ") {
            break;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            old_path = parse_path_side(rest, b'a');
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            new_path = parse_path_side(rest, b'b');
            i += 1;
            continue;
        }
        if line.starts_with("@@ -") {
            let (hunk, next) = parse_hunk(lines, i)?;
            hunks.push(hunk);
            i = next;
            continue;
        }
        if line.starts_with("new file mode") {
            is_new_file = true;
            // "new file mode 100644"（八进制文本）。
            new_file_mode = line.split_whitespace().nth(3).and_then(parse_mode);
            new_mode = new_file_mode;
            i += 1;
            continue;
        }
        if line.starts_with("deleted file mode") {
            is_deleted = true;
            old_mode = line.split_whitespace().nth(3).and_then(parse_mode);
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("old mode ") {
            old_mode = parse_mode(rest.trim());
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("new mode ") {
            new_mode = parse_mode(rest.trim());
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("similarity index ") {
            similarity = rest
                .trim()
                .trim_end_matches('%')
                .parse::<u32>()
                .ok();
            i += 1;
            continue;
        }
        if line.starts_with("rename from ") {
            is_rename = true;
            old_path = Some(unescape_path(
                line.trim_start_matches("rename from ").trim_end_matches('\r'),
            ));
            i += 1;
            continue;
        }
        if line.starts_with("rename to ") {
            is_rename = true;
            new_path = Some(unescape_path(
                line.trim_start_matches("rename to ").trim_end_matches('\r'),
            ));
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("index ") {
            // `index <old>..<new>[ <mode>]`：模式变化时 git 不写 mode，
            // 普通修改则把同一 mode 写在这里。仅作为 missing 时的兜底。
            if let Some(mode) = rest.split_whitespace().nth(1).and_then(parse_mode) {
                if old_mode.is_none() && !is_new_file {
                    old_mode = Some(mode);
                }
                if new_mode.is_none() && !is_deleted {
                    new_mode = Some(mode);
                }
            }
            i += 1;
            continue;
        }
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            is_binary = true;
            i += 1;
            continue;
        }
        // index/old mode/new mode/similarity/copy from/copy to 等摘要行：跳过。
        // 但注意 `copy from/to` 也会带路径，与 rename 同理可在此扩展。
        i += 1;
    }

    if old_path.is_none() && new_path.is_none() {
        // 纯 mode 变更等场景没有 ---/+++，退回从 `diff --git` 行解析。
        let (a, b) = paths_from_git_line(lines[start])?;
        old_path = old_path.or(a);
        new_path = new_path.or(b);
        if old_path.is_none() && new_path.is_none() {
            return Result::Err(ParseError::MissingPaths { line_no: start + 1 });
        }
    }

    // 与 `--- /dev/null` / `+++ /dev/null` 的规范表示保持一致：
    // 空的新文件/删除文件没有 `---`/`+++` 行，路径从 diff 头兜底得到，
    // 这里把不可能存在的旧/新侧路径归一为 None。
    if is_new_file {
        old_path = None;
    }
    if is_deleted {
        new_path = None;
    }

    let file = FilePatch {
        old_path,
        new_path,
        is_new_file,
        is_deleted,
        is_rename,
        new_file_mode,
        old_mode,
        new_mode,
        similarity,
        is_binary,
        hunks,
    };
    Ok((file, i))
}

/// 解析八进制文件模式（如 `100644`）。
fn parse_mode(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim(), 8).ok()
}

/// 解析 `--- a/<path>` / `+++ b/<path>`（`/dev/null` → None）。
fn parse_path_side(rest: &str, prefix: u8) -> Option<String> {
    let rest = rest.trim_end_matches(['\r', '\n']);
    if rest == "/dev/null" {
        return None;
    }
    let decoded = if rest.starts_with('"') {
        // 引号路径后可能跟 TAB / 时间戳（git 对含空格路径会追加 TAB）。
        let end = find_quoted_end(rest)?;
        c_unquote(&rest[..=end])?
    } else {
        // 未引号路径：路径本身含 TAB 时 git 会改用引号，这里按首个 TAB
        // 截断 git 追加的分隔符/时间戳。
        rest.split('\t').next().unwrap_or(rest).to_string()
    };
    let expected = [prefix, b'/'];
    decoded
        .strip_prefix(std::str::from_utf8(&expected).ok()?)
        .map(str::to_string)
}

/// 从 `diff --git a/<old> b/<new>` 行提取两个路径（尽力而为，处理引号）。
fn paths_from_git_line(line: &str) -> Result<(Option<String>, Option<String>), ParseError> {
    let rest = line.strip_prefix("diff --git ").unwrap_or("");
    if rest.starts_with('"') {
        // 两个 C 风格引号路径。
        let mut parts = Vec::new();
        let mut s = rest;
        while let Some(end) = find_quoted_end(s) {
            let raw = &s[..=end];
            parts.push(c_unquote(raw));
            s = s[end + 1..].trim_start();
            if parts.len() == 2 {
                break;
            }
        }
        if parts.len() == 2 {
            return Ok((
                parts[0].as_ref().and_then(|p| p.strip_prefix("a/").map(str::to_string)),
                parts[1].as_ref().and_then(|p| p.strip_prefix("b/").map(str::to_string)),
            ));
        }
        return Result::Err(ParseError::MissingPaths { line_no: 0 });
    }
    // 未引号路径：在 ` b/` 处切分（取最后一个可行的切分点）。
    if let Some(pos) = rest.rfind(" b/") {
        let old = rest[..pos].strip_prefix("a/");
        let new = rest[pos + 1..].strip_prefix("b/");
        return Ok((old.map(str::to_string), new.map(str::to_string)));
    }
    Err(ParseError::MissingPaths { line_no: 0 })
}

/// 找到引号字符串（自 s[0] == '"' 起）的结束引号下标，处理 `\"` 转义。
fn find_quoted_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    debug_assert_eq!(bytes[0], b'"');
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// C 风格去引号：`"\346\226\207.txt"` / `\"` / `\\` / `\t` 等。
fn c_unquote(s: &str) -> Option<String> {
    let s = s.strip_prefix('"')?;
    let s = s.strip_suffix('"').unwrap_or(s);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b't' => out.push(b'\t'),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b'0'..=b'7' => {
                        // 最多 3 位八进制。
                        let mut val: u32 = 0;
                        let mut n = 0;
                        while i < bytes.len() && n < 3 {
                            match bytes[i] {
                                b'0'..=b'7' => {
                                    val = val * 8 + u32::from(bytes[i] - b'0');
                                    i += 1;
                                    n += 1;
                                }
                                _ => break,
                            }
                        }
                        i -= 1; // 循环末尾统一 i += 1
                        out.push(u8::try_from(val).ok()?);
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// 对未引号路径不做处理，对引号路径去引号（rename from/to 行）。
fn unescape_path(s: &str) -> String {
    if s.starts_with('"') {
        c_unquote(s).unwrap_or_else(|| s.to_string())
    } else {
        s.to_string()
    }
}

/// 解析 hunk 头 `@@ -a[,b] +c[,d] @@ section`。
/// count 省略时为 1；显式 0（纯插入/删除）保留。
fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32, Option<String>)> {
    let mut rest = line.strip_prefix("@@ -")?;
    let (old_start, old_count, r) = parse_num_count(rest)?;
    rest = r;
    let rest2 = rest.strip_prefix(' ')?.strip_prefix('+')?;
    let (new_start, new_count, r) = parse_num_count(rest2)?;
    rest = r;
    let rest3 = rest.strip_prefix(" @@")?;
    let section = rest3.strip_prefix(' ').map(str::to_string);
    Some((old_start, old_count, new_start, new_count, section))
}

/// 解析 `<num>[,<num>]`，返回 (num, count, 余下文本)。
fn parse_num_count(s: &str) -> Option<(u32, u32, &str)> {
    let num_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if num_end == 0 {
        return None;
    }
    let num: u32 = s[..num_end].parse().ok()?;
    let rest = &s[num_end..];
    if let Some(rest) = rest.strip_prefix(',') {
        let digits_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits_end == 0 {
            return None;
        }
        let count: u32 = rest[..digits_end].parse().ok()?;
        Some((num, count, &rest[digits_end..]))
    } else {
        Some((num, 1, rest))
    }
}

/// 解析一个 hunk 及其 body，返回该 hunk 与下一个待读取下标。
fn parse_hunk(lines: &[&str], start: usize) -> Result<(Hunk, usize), ParseError> {
    let (old_start, old_count, new_start, new_count, section) =
        parse_hunk_header(lines[start]).ok_or_else(|| ParseError::UnexpectedBodyLine {
            line_no: start + 1,
            line: lines[start].to_string(),
        })?;

    let mut hunk = Hunk {
        old_start,
        old_count,
        new_start,
        new_count,
        section,
        lines: Vec::new(),
    };
    let mut old_no = old_start;
    let mut new_no = new_start;
    let mut seen_old: u32 = 0;
    let mut seen_new: u32 = 0;

    let mut i = start + 1;
    while i < lines.len() {
        // 行数已凑满即结束；但紧随的 `\ No newline` 标记仍需消费
        // （git 的标记行出现在行数凑满之后）。
        if seen_old == old_count && seen_new == new_count {
            if lines.get(i).is_some_and(|l| l.starts_with('\\')) {
                if let Some(last) = hunk.lines.last_mut() {
                    last.no_newline = true;
                }
                i += 1;
            }
            break;
        }
        let line = lines[i];
        if line.is_empty() && (old_count == 0 || new_count == 0) {
            // 纯插入/纯删除 hunk 的空正文边界兜底（split 产生的尾部空行）。
            break;
        }
        match line.chars().next() {
            Some(' ') => {
                hunk.lines.push(PatchLine {
                    kind: LineKind::Context,
                    old_lineno: Some(old_no),
                    new_lineno: Some(new_no),
                    content: line[1..].to_string(),
                    no_newline: false,
                });
                old_no += 1;
                new_no += 1;
                seen_old += 1;
                seen_new += 1;
            }
            Some('+') => {
                hunk.lines.push(PatchLine {
                    kind: LineKind::Addition,
                    old_lineno: None,
                    new_lineno: Some(new_no),
                    content: line[1..].to_string(),
                    no_newline: false,
                });
                new_no += 1;
                seen_new += 1;
            }
            Some('-') => {
                hunk.lines.push(PatchLine {
                    kind: LineKind::Deletion,
                    old_lineno: Some(old_no),
                    new_lineno: None,
                    content: line[1..].to_string(),
                    no_newline: false,
                });
                old_no += 1;
                seen_old += 1;
            }
            Some('\\') => {
                // `\ No newline at end of file`：挂到前一行。
                if let Some(last) = hunk.lines.last_mut() {
                    last.no_newline = true;
                }
                // 该行不消耗任何计数。
                i += 1;
                continue;
            }
            None => {
                // 空原始行：git 对空上下文行会输出单个空格；裸空行视为
                // 空内容的上下文行以保持兼容。
                hunk.lines.push(PatchLine {
                    kind: LineKind::Context,
                    old_lineno: Some(old_no),
                    new_lineno: Some(new_no),
                    content: String::new(),
                    no_newline: false,
                });
                old_no += 1;
                new_no += 1;
                seen_old += 1;
                seen_new += 1;
            }
            Some(_) => {
                return Result::Err(ParseError::UnexpectedBodyLine {
                    line_no: i + 1,
                    line: line.to_string(),
                });
            }
        }
        i += 1;
    }

    if seen_old != old_count || seen_new != new_count {
        return Result::Err(ParseError::HunkCountMismatch {
            header_line: start + 1,
            declared: (old_count, new_count),
            actual: (seen_old, seen_new),
        });
    }
    Ok((hunk, i))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 注意：Rust 字符串的 `\` 换行续行会吞掉下一行行首空白，
    // 上下文行（前导空格）必须用 concat! 逐段拼接。
    const SIMPLE: &str = concat!(
        "diff --git a/src/lib.rs b/src/lib.rs\n",
        "index 1234567..89abcde 100644\n",
        "--- a/src/lib.rs\n",
        "+++ b/src/lib.rs\n",
        "@@ -1,3 +1,5 @@ fn main() {\n",
        " line1\n",
        "-line2\n",
        "+line2 新\n",
        "+line2b\n",
        " line3\n",
        "+line4\n",
        "@@ -10,3 +11,3 @@\n",
        " ctx\n",
        "-del\n",
        "+add\n",
        " tail\n",
    );

    #[test]
    fn parses_simple_two_hunk_patch() {
        let files = parse_patch(SIMPLE).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.old_path.as_deref(), Some("src/lib.rs"));
        assert_eq!(f.new_path.as_deref(), Some("src/lib.rs"));
        assert!(!f.is_new_file && !f.is_deleted && !f.is_binary);
        assert_eq!(f.hunks.len(), 2);
        let h0 = &f.hunks[0];
        assert_eq!((h0.old_start, h0.old_count), (1, 3));
        assert_eq!((h0.new_start, h0.new_count), (1, 5));
        assert_eq!(h0.section.as_deref(), Some("fn main() {"));
        let kinds: Vec<LineKind> = h0.lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LineKind::Context,
                LineKind::Deletion,
                LineKind::Addition,
                LineKind::Addition,
                LineKind::Context,
                LineKind::Addition,
            ]
        );
        assert_eq!(h0.lines[2].content, "line2 新");
        assert_eq!(h0.lines[2].new_lineno, Some(2));
        assert_eq!(h0.lines[1].old_lineno, Some(2));
        let h1 = &f.hunks[1];
        assert_eq!((h1.old_start, h1.old_count), (10, 3));
        assert_eq!((h1.new_start, h1.new_count), (11, 3));
        assert_eq!(h1.lines[1].kind, LineKind::Deletion);
        assert_eq!(h1.lines[2].new_lineno, Some(12));
    }

    #[test]
    fn parses_no_newline_marker() {
        let patch = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "index 111..222 100644\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1 +1 @@\n",
            "-old end\n",
            "\\ No newline at end of file\n",
            "+new end\n",
            "\\ No newline at end of file\n",
        );
        let files = parse_patch(patch).unwrap();
        let h = &files[0].hunks[0];
        assert_eq!(h.lines.len(), 2);
        assert!(h.lines[0].no_newline);
        assert!(h.lines[1].no_newline);
        assert_eq!(h.lines[0].content, "old end");
        assert_eq!(h.lines[1].content, "new end");
    }

    #[test]
    fn preserves_crlf_and_long_lines() {
        let patch = concat!(
            "diff --git a/crlf.txt b/crlf.txt\n",
            "--- a/crlf.txt\n",
            "+++ b/crlf.txt\n",
            "@@ -1,2 +1,2 @@\n",
            "-kept crlf\r\n",
            "+kept crlf 改\r\n",
            " ctx keep\r\n",
        );
        let files = parse_patch(patch).unwrap();
        let h = &files[0].hunks[0];
        assert_eq!(h.lines[0].content, "kept crlf\r");
        assert_eq!(h.lines[1].content, "kept crlf 改\r");
        assert_eq!(h.lines[2].content, "ctx keep\r");
        // 超长行（16 KB）不受解析影响。
        let long = "x".repeat(16 * 1024);
        let patch = format!(
            "diff --git a/l b/l\n--- a/l\n+++ b/l\n@@ -1 +1 @@\n-old\n+{long}\n"
        );
        let files = parse_patch(&patch).unwrap();
        assert_eq!(files[0].hunks[0].lines[1].content.len(), 16 * 1024);
    }

    #[test]
    fn parses_quoted_non_ascii_path() {
        // "文\346\234\254.txt" 中的八进制转义对应 UTF-8 字节。
        let patch = "diff --git \"a/\\346\\226\\207\\346\\234\\254.txt\" \"b/\\346\\226\\207\\346\\234\\254.txt\"\n\
index 111..222 100644\n\
--- \"a/\\346\\226\\207\\346\\234\\254.txt\"\n\
+++ \"b/\\346\\226\\207\\346\\234\\254.txt\"\n\
@@ -1 +1 @@\n\
-a\n\
+b\n";
        let files = parse_patch(patch).unwrap();
        // \346\226\207 = 文（E6 96 87），\346\234\254 = 本（E6 9C AC）。
        assert_eq!(files[0].old_path.as_deref(), Some("文本.txt"));
        assert_eq!(files[0].new_path.as_deref(), Some("文本.txt"));
    }

    #[test]
    fn parses_paths_with_git_tab_separator() {
        let quoted = "diff --git \"a/\\347\\233\\256\\345\\275\\225 with space.txt\" \"b/\\347\\233\\256\\345\\275\\225 with space.txt\"\n\
--- \"a/\\347\\233\\256\\345\\275\\225 with space.txt\"\t\n\
+++ \"b/\\347\\233\\256\\345\\275\\225 with space.txt\"\t\n\
@@ -1 +1 @@\n\
-a\n\
+b\n";
        let files = parse_patch(quoted).unwrap();
        assert_eq!(
            files[0].old_path.as_deref(),
            Some("目录 with space.txt")
        );
        assert_eq!(
            files[0].new_path.as_deref(),
            Some("目录 with space.txt")
        );

        let unquoted = "diff --git a/foo bar.txt b/foo bar.txt\n\
--- a/foo bar.txt\t\n\
+++ b/foo bar.txt\t\n\
@@ -1 +1 @@\n\
-a\n\
+b\n";
        let files = parse_patch(unquoted).unwrap();
        assert_eq!(files[0].old_path.as_deref(), Some("foo bar.txt"));
        assert_eq!(files[0].new_path.as_deref(), Some("foo bar.txt"));
    }

    #[test]
    fn parses_new_and_deleted_files() {
        let patch = "diff --git a/new.txt b/new.txt\n\
new file mode 100644\n\
index 0000000..1111111\n\
--- /dev/null\n\
+++ b/new.txt\n\
@@ -0,0 +1,2 @@\n\
+first\n\
+second\n\
diff --git a/gone.txt b/gone.txt\n\
deleted file mode 100644\n\
index 3333333..0000000\n\
--- a/gone.txt\n\
+++ /dev/null\n\
@@ -1,2 +0,0 @@\n\
-one\n\
-two\n";
        let files = parse_patch(patch).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files[0].is_new_file);
        assert_eq!(files[0].old_path, None);
        assert_eq!(files[0].hunks[0].lines[0].old_lineno, None);
        assert!(files[1].is_deleted);
        assert_eq!(files[1].new_path, None);
    }

    #[test]
    fn rejects_count_mismatch() {
        let bad = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-a\n+b\n";
        assert!(matches!(
            parse_patch(bad),
            Result::Err(ParseError::HunkCountMismatch { .. })
        ));
    }

    #[test]
    fn parses_rename_and_mode_metadata() {
        let patch = concat!(
            "diff --git a/old.txt b/new.txt\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "similarity index 92%\n",
            "rename from old.txt\n",
            "rename to new.txt\n",
            "--- a/old.txt\n",
            "+++ b/new.txt\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
        );
        let files = parse_patch(patch).unwrap();
        let file = &files[0];
        assert!(file.is_rename);
        assert!(!file.is_new_file && !file.is_deleted && !file.is_binary);
        assert_eq!(file.old_path.as_deref(), Some("old.txt"));
        assert_eq!(file.new_path.as_deref(), Some("new.txt"));
        assert_eq!(file.old_mode, Some(0o100644));
        assert_eq!(file.new_mode, Some(0o100755));
        assert_eq!(file.similarity, Some(92));
        assert!(file.has_mode_change());
        assert!(!file.is_metadata_only());
    }

    #[test]
    fn parses_binary_and_metadata_only_files() {
        let binary = concat!(
            "diff --git a/bin.dat b/bin.dat\n",
            "index 1111111..2222222 100644\n",
            "Binary files a/bin.dat and b/bin.dat differ\n",
        );
        let files = parse_patch(binary).unwrap();
        assert!(files[0].is_binary);
        assert_eq!(files[0].target_path(), Some("bin.dat"));

        let empty_new =
            "diff --git a/empty b/empty\nnew file mode 100644\nindex 0000000..e69de29\n";
        let files = parse_patch(empty_new).unwrap();
        let file = &files[0];
        assert!(file.is_new_file);
        assert_eq!(file.old_path, None);
        assert_eq!(file.new_path.as_deref(), Some("empty"));
        assert_eq!(file.new_file_mode, Some(0o100644));
        assert_eq!(file.old_mode, None);
        assert_eq!(file.new_mode, Some(0o100644));
        assert!(file.hunks.is_empty());
        assert!(file.is_metadata_only());

        let empty_deleted =
            "diff --git a/gone b/gone\ndeleted file mode 100755\nindex e69de29..0000000\n";
        let files = parse_patch(empty_deleted).unwrap();
        let file = &files[0];
        assert!(file.is_deleted);
        assert_eq!(file.old_path.as_deref(), Some("gone"));
        assert_eq!(file.new_path, None);
        assert_eq!(file.old_mode, Some(0o100755));
        assert_eq!(file.new_mode, None);
        assert!(file.is_metadata_only());
    }
}
