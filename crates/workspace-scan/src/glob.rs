//! 最小 glob 匹配器（无第三方依赖）。
//!
//! 支持 `*`（不跨 `/`）、`**`（跨 `/`，含 `**/` 零或多段语义）、`?`、
//! `[abc]` / `[a-z]` / `[!a-z]` 字符类。不含 `/` 的模式匹配目录名；
//! 含 `/` 的模式匹配相对扫描根的 `/` 分隔路径。

use std::collections::HashSet;

pub struct GlobMatcher {
    names: Vec<String>,
    patterns: Vec<Vec<char>>,
}

impl GlobMatcher {
    pub fn new(prune_names: &[String], custom_globs: &[String]) -> Self {
        Self {
            names: prune_names
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect(),
            patterns: custom_globs
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.replace('\\', "/").chars().collect())
                .collect(),
        }
    }

    pub fn is_pruned(&self, rel_path: &str, name: &str) -> bool {
        if self.names.iter().any(|prune| {
            if cfg!(windows) {
                prune.eq_ignore_ascii_case(name)
            } else {
                prune == name
            }
        }) {
            return true;
        }
        for pattern in &self.patterns {
            let text = if pattern.contains(&'/') {
                rel_path
            } else {
                name
            };
            if glob_match(pattern, text) {
                return true;
            }
        }
        false
    }
}

fn glob_match(pattern: &[char], text: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let mut memo: HashSet<(usize, usize)> = HashSet::new();
    go(pattern, &text, 0, 0, &mut memo)
}

fn go(
    pattern: &[char],
    text: &[char],
    pi: usize,
    ti: usize,
    failed: &mut HashSet<(usize, usize)>,
) -> bool {
    if failed.contains(&(pi, ti)) {
        return false;
    }
    let result = match_char(pattern, text, pi, ti, failed);
    if !result {
        failed.insert((pi, ti));
    }
    result
}

fn match_char(
    pattern: &[char],
    text: &[char],
    pi: usize,
    ti: usize,
    failed: &mut HashSet<(usize, usize)>,
) -> bool {
    if pi == pattern.len() {
        return ti == text.len();
    }
    match pattern[pi] {
        '*' if pattern.get(pi + 1) == Some(&'*') => {
            // `**/` 可匹配零个目录段，或匹配到某个 `/` 为止的任意段。
            if pattern.get(pi + 2) == Some(&'/') {
                if go(pattern, text, pi + 3, ti, failed) {
                    return true;
                }
                for k in ti..text.len() {
                    if text[k] == '/' && go(pattern, text, pi + 3, k + 1, failed) {
                        return true;
                    }
                }
                false
            } else {
                for k in ti..=text.len() {
                    if go(pattern, text, pi + 2, k, failed) {
                        return true;
                    }
                }
                false
            }
        }
        '*' => {
            let mut k = ti;
            loop {
                if go(pattern, text, pi + 1, k, failed) {
                    return true;
                }
                if k == text.len() || text[k] == '/' {
                    return false;
                }
                k += 1;
            }
        }
        '?' => {
            ti < text.len()
                && text[ti] != '/'
                && go(pattern, text, pi + 1, ti + 1, failed)
        }
        '[' => {
            if let Some((end, class_match)) = match_class(pattern, pi, text.get(ti).copied()) {
                class_match && go(pattern, text, end, ti + 1, failed)
            } else {
                ti < text.len()
                    && text[ti] == '['
                    && go(pattern, text, pi + 1, ti + 1, failed)
            }
        }
        literal => {
            ti < text.len()
                && text[ti] == literal
                && go(pattern, text, pi + 1, ti + 1, failed)
        }
    }
}

fn match_class(pattern: &[char], open: usize, candidate: Option<char>) -> Option<(usize, bool)> {
    let mut i = open + 1;
    let mut negate = false;
    if matches!(pattern.get(i), Some('!') | Some('^')) {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < pattern.len() {
        if pattern[i] == ']' && !first {
            let outcome = match candidate {
                Some(ch) if ch != '/' => matched != negate,
                _ => false,
            };
            return Some((i + 1, outcome));
        }
        first = false;
        if i + 2 < pattern.len() && pattern[i + 1] == '-' && pattern[i + 2] != ']' {
            if let Some(ch) = candidate
                && pattern[i] <= ch
                && ch <= pattern[i + 2]
            {
                matched = true;
            }
            i += 3;
        } else {
            if candidate == Some(pattern[i]) {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_does_not_cross_slash() {
        assert!(glob_match(&"*.rs".chars().collect::<Vec<_>>(), "main.rs"));
        assert!(!glob_match(&"*.rs".chars().collect::<Vec<_>>(), "src/main.rs"));
    }

    #[test]
    fn double_star_slash_matches_zero_or_more_segments() {
        let pat: Vec<char> = "**/generated".chars().collect();
        assert!(glob_match(&pat, "generated"));
        assert!(glob_match(&pat, "a/generated"));
        assert!(glob_match(&pat, "a/b/generated"));
        assert!(!glob_match(&pat, "a/generated2"));
    }

    #[test]
    fn question_and_class() {
        let q: Vec<char> = "dir?".chars().collect();
        assert!(glob_match(&q, "dir1"));
        assert!(!glob_match(&q, "dir12"));
        let cls: Vec<char> = "tmp[0-9]".chars().collect();
        assert!(glob_match(&cls, "tmp7"));
        assert!(!glob_match(&cls, "tmpx"));
        let neg: Vec<char> = "tmp[!0-9]".chars().collect();
        assert!(glob_match(&neg, "tmpx"));
        assert!(!glob_match(&neg, "tmp7"));
    }

    #[test]
    fn matcher_uses_basename_or_relative_path() {
        let matcher = GlobMatcher::new(
            &["target".to_string()],
            &[
                "ignored_*".to_string(),
                "**/generated".to_string(),
                "a/b/only".to_string(),
            ],
        );
        assert!(matcher.is_pruned("x/target", "target"));
        assert!(matcher.is_pruned("ignored_me", "ignored_me"));
        assert!(matcher.is_pruned("a/b/generated", "generated"));
        assert!(matcher.is_pruned("a/b/only", "only"));
        assert!(!matcher.is_pruned("a/b/other", "other"));
    }
}
