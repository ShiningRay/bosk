//! 行级 / 词级 diff 计算（docs/plan.md §6.2）。
//!
//! 算法：`imara-diff` 的 **histogram**（git 同源）+ **indent heuristic**
//! （[`Diff::postprocess_lines`]），与 plan §6.2 指定一致。
//! 行级 diff 直接用 `imara-diff` 内建的按行 tokenizer（`&str` 自带
//! `TokenSource` 实现）；词级 diff 用 CJK 感知的自定义 tokenizer
//! （ASCII 词元成组、CJK 单字成元），供 UI 层做词级内联高亮。

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use std::ops::Range;

/// 行级 diff：返回 hunk 列表（`hunk.before` 是旧文本的行下标区间、
/// `hunk.after` 是新文本的行下标区间；行下标含 `\n` 结尾的行 token 序号）。
pub fn line_hunks(before: &str, after: &str) -> Vec<imara_diff::Hunk> {
    let input = InternedInput::new(before, after);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks().collect()
}

/// 词级 diff：返回 hunk 列表（token 下标，token 由 [`word_tokens`] 切分）。
pub fn word_hunks(before: &str, after: &str) -> Vec<imara_diff::Hunk> {
    let input = InternedInput::new(
        WordTokenSource { text: before },
        WordTokenSource { text: after },
    );
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks().collect()
}

/// 词级 diff 的便捷形式：把 hunk 换算成两侧文本的**字节区间**，
/// 直接可用于行内高亮：`(旧行字节区间列表, 新行字节区间列表)`。
/// 区间按出现顺序排列、互不重叠，覆盖全部被改动的词元。
pub fn word_diff_char_spans(before: &str, after: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let old_tokens = word_tokens(before);
    let new_tokens = word_tokens(after);
    let input = InternedInput::new(
        WordTokenSource { text: before },
        WordTokenSource { text: after },
    );
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    for hunk in diff.hunks() {
        for idx in hunk.before {
            old_spans.push(token_span(&old_tokens, idx));
        }
        for idx in hunk.after {
            new_spans.push(token_span(&new_tokens, idx));
        }
    }
    (old_spans, new_spans)
}

/// token 下标 → 该 token 在原文本中的字节区间（相邻 token 拼接无缝）。
fn token_span(tokens: &[&str], idx: u32) -> Range<usize> {
    let idx = idx as usize;
    let start: usize = tokens[..idx].iter().map(|t| t.len()).sum();
    start..start + tokens[idx].len()
}

/// CJK 感知分词：
/// - 连续 ASCII 字母/数字/`_` 归为一个词元；
/// - CJK（统一表意文字、假名、谚文、全角形式等）逐字成元；
/// - 连续空白归为一个词元；
/// - 其余标点逐字成元。
pub fn word_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0usize;
    let mut iter = text.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        let class = char_class(ch);
        let mut end = idx + ch.len_utf8();
        // Word/Whitespace 类向后吞掉同类字符；Cjk 与 Other（标点）逐字成元。
        if class == CharClass::Word || class == CharClass::Whitespace {
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if char_class(next_ch) == class {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        }
        tokens.push(&text[start..end]);
        start = end;
    }
    tokens
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Whitespace,
    Cjk,
    Other,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Whitespace
    } else if c.is_ascii_alphanumeric() || c == '_' {
        CharClass::Word
    } else if is_cjk(c) {
        CharClass::Cjk
    } else {
        CharClass::Other
    }
}

/// 常用 CJK 区块：CJK 标点、假名、扩展 A、统一表意文字、谚文、
/// 兼容表意文字、全角/半角形式、扩展 B～兼容补充。
fn is_cjk(c: char) -> bool {
    let u = u32::from(c);
    (0x3000..=0x30FF).contains(&u)
        || (0x3400..=0x4DBF).contains(&u)
        || (0x4E00..=0x9FFF).contains(&u)
        || (0xAC00..=0xD7AF).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFF00..=0xFFEF).contains(&u)
        || (0x20000..=0x2FA1F).contains(&u)
}

/// [`word_tokens`] 的 `TokenSource` 适配（词元类型 `&str`，生命周期
/// 由 `InternedInput::new` 的调用点约束，与内建 `&str` 实现同构）。
struct WordTokenSource<'a> {
    text: &'a str,
}

impl<'a> TokenSource for WordTokenSource<'a> {
    type Token = &'a str;
    type Tokenizer = std::vec::IntoIter<&'a str>;

    fn tokenize(&self) -> Self::Tokenizer {
        word_tokens(self.text).into_iter()
    }

    fn estimate_tokens(&self) -> u32 {
        // 词元数上限的粗略估计：字符数（仅用于容量预估）。
        u32::try_from(self.text.chars().count()).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_basic() {
        // b→B 是一处替换；d 是纯插入（与 c 之间隔着未变行，无法合并）。
        let hunks = line_hunks("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].before, 1..2);
        assert_eq!(hunks[0].after, 1..2);
        assert_eq!(hunks[1].before, 3..3);
        assert_eq!(hunks[1].after, 3..4);
    }

    #[test]
    fn line_diff_identical_is_empty() {
        assert!(line_hunks("same\ntext\n", "same\ntext\n").is_empty());
    }

    #[test]
    fn word_tokens_groups_ascii_and_cjk_per_char() {
        let toks = word_tokens("fn 中文注释(x: u32) → 'a'");
        assert_eq!(
            toks,
            vec![
                "fn", " ", "中", "文", "注", "释", "(", "x", ":", " ", "u32", ")", " ", "→", " ",
                "'", "a", "'"
            ]
        );
    }

    #[test]
    fn word_diff_highlights_only_changed_word() {
        let (old_spans, new_spans) = word_diff_char_spans("let count = 42;", "let count = 43;");
        // 42 → 43：两侧各只有一个改动词元，区间落在 "42"/"43" 的字节上。
        assert_eq!(old_spans, vec![12..14]);
        assert_eq!(new_spans, vec![12..14]);
    }

    #[test]
    fn word_diff_cjk() {
        // "注释" → "備注"：histogram 把未变的「注」滑动到新位置，
        // 改动落点为「释」↔「備」。断言只要求被改动的单字内容正确。
        let (old_spans, new_spans) = word_diff_char_spans("中文注释", "中文備注");
        let old_texts: Vec<&str> = old_spans
            .iter()
            .map(|r| &"中文注释"[r.clone()])
            .collect();
        let new_texts: Vec<&str> = new_spans
            .iter()
            .map(|r| &"中文備注"[r.clone()])
            .collect();
        assert_eq!(old_texts, vec!["释"]);
        assert_eq!(new_texts, vec!["備"]);
    }
}
