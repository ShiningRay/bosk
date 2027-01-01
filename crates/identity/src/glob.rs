//! 轻量 glob 匹配与规则特异性排序。
//!
//! 支持通配符：
//! - `*`：匹配任意长度字符序列，但不跨 `/`；
//! - `**`：匹配任意长度字符序列（可跨 `/`）；`**/` 也可匹配零个目录段；
//! - `?`：匹配单个非 `/` 字符。
//!
//! 用于目录规则与 remote URL 规则。remote URL 规则遵循 git
//! `hasconfig:remote.*.url:` 的模式语义（大小写敏感，`**` 可跨组件）。

use std::cmp::Reverse;

/// 规则特异性评分：越大越具体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Specificity {
    /// 第一个通配符之前的字面字符数（字面前缀长度）。
    pub(crate) literal_prefix: usize,
    /// 整条规则中的字面字符数（不含 `*` / `?`）。
    pub(crate) literal_chars: usize,
    /// 通配符字符数（`*` 与 `?` 各计 1；`**` 计 2）。
    pub(crate) wildcard_chars: usize,
}

impl Specificity {
    /// 排序键：字面前缀长 > 字面字符多 > 通配符少。
    pub(crate) fn rank(self) -> (usize, usize, Reverse<usize>) {
        (
            self.literal_prefix,
            self.literal_chars,
            Reverse(self.wildcard_chars),
        )
    }
}

pub(crate) fn specificity(pattern: &str) -> Specificity {
    let mut literal_prefix = 0usize;
    let mut prefix_open = true;
    let mut literal_chars = 0usize;
    let mut wildcard_chars = 0usize;
    for ch in pattern.chars() {
        match ch {
            '*' | '?' => {
                wildcard_chars += 1;
                prefix_open = false;
            }
            _ => {
                literal_chars += 1;
                if prefix_open {
                    literal_prefix += 1;
                }
            }
        }
    }
    Specificity {
        literal_prefix,
        literal_chars,
        wildcard_chars,
    }
}

/// `a` 是否比 `b` 更应胜出。
///
/// 确定性规则：先比 [`Specificity`]；完全相同则配置中靠前者（`index` 更小）胜出。
pub(crate) fn more_specific(
    a_pattern: &str,
    a_index: usize,
    b_pattern: &str,
    b_index: usize,
) -> bool {
    let a = (specificity(a_pattern).rank(), Reverse(a_index));
    let b = (specificity(b_pattern).rank(), Reverse(b_index));
    a > b
}

/// 判断 `text` 是否匹配 `pattern`。
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];
    glob_match_at(0, 0, &pattern, &text, &mut memo)
}

fn glob_match_at(
    pi: usize,
    ti: usize,
    pattern: &[char],
    text: &[char],
    memo: &mut [Vec<Option<bool>>],
) -> bool {
    if let Some(cached) = memo[pi][ti] {
        return cached;
    }
    let result = if pi == pattern.len() {
        ti == text.len()
    } else if pattern[pi] == '*' {
        if pi + 1 < pattern.len() && pattern[pi + 1] == '*' {
            let after = pi + 2;
            let zero = glob_match_at(after, ti, pattern, text, memo)
                || (pattern.get(after) == Some(&'/')
                    && glob_match_at(after + 1, ti, pattern, text, memo));
            zero || (ti < text.len() && glob_match_at(pi, ti + 1, pattern, text, memo))
        } else {
            glob_match_at(pi + 1, ti, pattern, text, memo)
                || (ti < text.len()
                    && text[ti] != '/'
                    && glob_match_at(pi, ti + 1, pattern, text, memo))
        }
    } else if pattern[pi] == '?' {
        ti < text.len() && text[ti] != '/' && glob_match_at(pi + 1, ti + 1, pattern, text, memo)
    } else {
        ti < text.len()
            && pattern[pi] == text[ti]
            && glob_match_at(pi + 1, ti + 1, pattern, text, memo)
    };
    memo[pi][ti] = Some(result);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_does_not_cross_slash_and_double_star_does() {
        assert!(glob_match("/home/me/work/*", "/home/me/work/repo"));
        assert!(!glob_match("/home/me/work/*", "/home/me/work/team/repo"));
        assert!(glob_match("/home/me/work/**", "/home/me/work/team/repo"));
        assert!(glob_match("/home/me/work/**", "/home/me/work/repo"));
        assert!(!glob_match("/home/me/work/**", "/home/me/workspace/repo"));
    }

    #[test]
    fn double_star_slash_matches_zero_segments() {
        assert!(glob_match("/a/**/b", "/a/b"));
        assert!(glob_match("/a/**/b", "/a/x/y/b"));
        assert!(glob_match("**/repo", "repo"));
        assert!(glob_match(
            "git@github.com:work-org/**",
            "git@github.com:work-org/repo.git"
        ));
        assert!(glob_match(
            "git@github.com:work-org/**",
            "git@github.com:work-org/team/repo.git"
        ));
        assert!(!glob_match(
            "git@github.com:work-org/**",
            "git@github.com:personal-org/repo.git"
        ));
    }

    #[test]
    fn question_mark_matches_one_non_slash_char() {
        assert!(glob_match("/a/?/c", "/a/b/c"));
        assert!(!glob_match("/a/?/c", "/a/bb/c"));
        assert!(!glob_match("/a/?/c", "/a///c"));
    }

    #[test]
    fn specificity_prefers_longer_literal_prefix_then_more_literals_then_fewer_wildcards() {
        let broad = "/home/me/work/**";
        let team = "/home/me/work/team/**";
        assert!(specificity(team) > specificity(broad));
        assert!(more_specific(team, 5, broad, 0));

        let single = "/home/me/work/*";
        assert!(more_specific(single, 3, broad, 1));

        // 完全相同：配置中靠前者胜出。
        assert!(more_specific(broad, 0, broad, 1));
        assert!(!more_specific(broad, 1, broad, 0));
    }
}
