//! Commit 消息 `#123` 链接解析（issue #68 / docs/plan.md §10.14 P3）。
//!
//! # 规则
//! - 解析 commit 消息中的 `#<number>`（1..=10 位数字，number > 0）；
//! - 不匹配紧邻字母/数字/下划线/`#`/`&` 之前的 `#`（避免 `abc#1`、`&#123;`
//!   误判），也不匹配数字后紧跟字母/数字/下划线的片段（`#123abc`）；
//! - 链接地址为 `https://<host>/<owner>/<repo>/issues/<number>`；GitHub 对
//!   PR 编号的 `/issues/N` 会自动重定向到 `/pull/N`，因此 issue 与 PR 共用；
//! - 仅由调用方在确认仓库是 GitHub remote 时启用（本模块只做纯解析）；
//! - [`split_issue_segments`] 把消息切成文本 / 链接片段，供 UI 在不破坏
//!   现有渲染的前提下把 `#123` 渲染为可点击控件。

use crate::host::GitHubHost;

/// 一条 `#123` 引用（包含在原文中的字节区间与目标 URL）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IssueRef {
    pub number: u64,
    /// 在原文中的字节起始位置（`#` 的偏移）。
    pub start: usize,
    /// 在原文中的字节结束位置（最后一个数字之后）。
    pub end: usize,
    pub url: String,
}

impl IssueRef {
    /// 原文中的引用文本（如 `#123`）。
    pub fn raw<'a>(&self, text: &'a str) -> &'a str {
        &text[self.start..self.end]
    }
}

/// commit 消息渲染片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitTextSegment<'a> {
    Text(&'a str),
    IssueLink {
        text: &'a str,
        number: u64,
        url: &'a str,
    },
}

/// 构造 issue/PR 链接 URL（`{web_base}/{owner}/{repo}/issues/{number}`）。
pub fn issue_url(web_base: &str, owner: &str, repo: &str, number: u64) -> String {
    format!(
        "{}/{}/{}/issues/{}",
        web_base.trim_end_matches('/'),
        owner.trim_matches('/'),
        repo.trim_matches('/'),
        number
    )
}

fn is_valid_boundary_before(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(ch) => !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '#' || ch == '&'),
    }
}

fn is_valid_boundary_after(next: Option<char>) -> bool {
    match next {
        None => true,
        Some(ch) => !(ch.is_ascii_alphanumeric() || ch == '_'),
    }
}

/// 扫描文本中的 `#123` 引用（不构造 URL）。
pub fn scan_issue_refs(text: &str) -> Vec<(usize, usize, u64)> {
    let bytes = text.as_bytes();
    let mut refs = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'#' {
            index += 1;
            continue;
        }
        let prev = text[..index].chars().next_back();
        if !is_valid_boundary_before(prev) {
            index += 1;
            continue;
        }
        let digits_start = index + 1;
        let mut digits_end = digits_start;
        while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
            digits_end += 1;
        }
        let digit_len = digits_end - digits_start;
        let next = text[digits_end..].chars().next();
        if digit_len == 0 || digit_len > 10 || !is_valid_boundary_after(next) {
            index += 1;
            continue;
        }
        let parsed = text[digits_start..digits_end].parse::<u64>().ok();
        match parsed {
            Some(number) if number > 0 => {
                refs.push((index, digits_end, number));
                index = digits_end;
            }
            _ => {
                index += 1;
            }
        }
    }
    refs
}

/// 解析 commit 消息中的 `#123` 引用并附带 GitHub issue/PR 链接。
pub fn parse_commit_issue_refs(
    text: &str,
    web_base: &str,
    owner: &str,
    repo: &str,
) -> Vec<IssueRef> {
    scan_issue_refs(text)
        .into_iter()
        .map(|(start, end, number)| IssueRef {
            number,
            start,
            end,
            url: issue_url(web_base, owner, repo, number),
        })
        .collect()
}

/// 把消息按引用切分为文本 / 链接片段（拼接所有片段文本等于原文）。
pub fn split_issue_segments<'a>(text: &'a str, refs: &'a [IssueRef]) -> Vec<CommitTextSegment<'a>> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;
    for reference in refs {
        if reference.start < cursor
            || reference.end > text.len()
            || reference.start >= reference.end
            || !text.is_char_boundary(reference.start)
            || !text.is_char_boundary(reference.end)
        {
            continue;
        }
        if reference.start > cursor {
            segments.push(CommitTextSegment::Text(&text[cursor..reference.start]));
        }
        segments.push(CommitTextSegment::IssueLink {
            text: &text[reference.start..reference.end],
            number: reference.number,
            url: &reference.url,
        });
        cursor = reference.end;
    }
    if cursor < text.len() {
        segments.push(CommitTextSegment::Text(&text[cursor..]));
    }
    segments
}

impl GitHubHost {
    /// issue / PR 的浏览器地址（PR 编号由 GitHub 自动重定向）。
    pub fn issue_url(&self, owner: &str, repo: &str, number: u64) -> String {
        issue_url(&self.web_base, owner, repo, number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_basic_refs_and_builds_issue_url() {
        let text = "fix: handle #12 and #345 (see #12)";
        let refs = parse_commit_issue_refs(text, "https://github.com", "ShiningRay", "bosk");
        let numbers: Vec<u64> = refs.iter().map(|r| r.number).collect();
        assert_eq!(numbers, vec![12, 345, 12]);
        assert_eq!(refs[0].url, "https://github.com/ShiningRay/bosk/issues/12");
        assert_eq!(refs[0].raw(text), "#12");
        assert_eq!(refs[1].raw(text), "#345");
        let host = GitHubHost::parse("ghe.example.com").unwrap();
        assert_eq!(
            host.issue_url("o", "r", 7),
            "https://ghe.example.com/o/r/issues/7"
        );
    }

    #[test]
    fn ignores_non_reference_hash_patterns() {
        let text = "abc#1 &#123; #0 #123abc foo_#9 (#) #99999999999";
        assert!(
            scan_issue_refs(text).is_empty(),
            "{:?}",
            scan_issue_refs(text)
        );
        assert_eq!(scan_issue_refs("v1 #1, #2.").len(), 2);
        assert_eq!(scan_issue_refs("(#3)").len(), 1);
        // `owner/repo#42` 是跨仓引用（不属于当前仓库链接），不解析为当前仓库 #42。
        assert!(scan_issue_refs("owner/repo#42").is_empty());
    }

    #[test]
    fn splits_text_into_segments_preserving_content() {
        let text = "merge #8 then #9 done";
        let refs = parse_commit_issue_refs(text, "https://github.com", "o", "r");
        let segments = split_issue_segments(text, &refs);
        let rebuilt: String = segments
            .iter()
            .map(|segment| match segment {
                CommitTextSegment::Text(text) => *text,
                CommitTextSegment::IssueLink { text, .. } => *text,
            })
            .collect();
        assert_eq!(rebuilt, text);
        assert_eq!(segments.len(), 5);
        assert!(matches!(
            &segments[1],
            CommitTextSegment::IssueLink { number: 8, url, .. }
                if *url == "https://github.com/o/r/issues/8"
        ));
        assert_eq!(segments[2], CommitTextSegment::Text(" then "));
    }

    #[test]
    fn no_refs_returns_single_text_segment() {
        let text = "no references here";
        let refs = parse_commit_issue_refs(text, "https://github.com", "o", "r");
        assert!(refs.is_empty());
        let segments = split_issue_segments(text, &refs);
        assert_eq!(segments, vec![CommitTextSegment::Text(text)]);
    }
}
