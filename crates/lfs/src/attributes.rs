//! `.gitattributes` scanning and LFS pointer file detection.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::LfsError;

/// Header line of a Git LFS pointer file.
pub const LFS_POINTER_HEADER: &str = "version https://git-lfs.github.com/spec/v1";

/// One `.gitattributes` line that sets `filter=lfs` for a pattern.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LfsAttributeRule {
    /// `.gitattributes` file path relative to the repository root.
    pub attributes_file: PathBuf,
    /// 1-based line number inside `attributes_file`.
    pub line_number: usize,
    /// Path pattern (first field of the line, unquoted).
    pub pattern: String,
    /// Original trimmed rule line.
    pub raw: String,
}

/// Scan `repo` recursively for `.gitattributes` lines containing `filter=lfs`.
///
/// `.git` directories are skipped. Unreadable nested directories or attribute
/// files are ignored; only the repository root itself must be readable.
pub fn scan_gitattributes(repo: &Path) -> Result<Vec<LfsAttributeRule>, LfsError> {
    let entries = fs::read_dir(repo).map_err(|error| LfsError::Io {
        context: "scan .gitattributes",
        path: Some(repo.to_path_buf()),
        message: error.to_string(),
    })?;
    let mut rules = Vec::new();
    walk_attributes(repo, &mut entries.into_iter(), &mut rules);
    rules.sort();
    Ok(rules)
}

fn walk_attributes(repo: &Path, entries: &mut std::fs::ReadDir, rules: &mut Vec<LfsAttributeRule>) {
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let Ok(file_type) = fs::symlink_metadata(&path).map(|meta| meta.file_type()) else {
            continue;
        };
        if file_type.is_dir() {
            if let Ok(child_entries) = fs::read_dir(&path) {
                let mut child_entries = child_entries;
                walk_attributes(repo, &mut child_entries, rules);
            }
        } else if file_type.is_file()
            && path.file_name().and_then(|name| name.to_str()) == Some(".gitattributes")
        {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let relative = path.strip_prefix(repo).unwrap_or(&path).to_path_buf();
            rules.extend(parse_gitattributes(&relative, &text));
        }
    }
}

/// Parse one `.gitattributes` document and collect `filter=lfs` rules.
pub fn parse_gitattributes(attributes_file: &Path, text: &str) -> Vec<LfsAttributeRule> {
    let mut rules = Vec::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((pattern, rest)) = split_pattern(line) else {
            continue;
        };
        if pattern.is_empty() {
            continue;
        }
        let filters_lfs = rest
            .split_whitespace()
            .any(|attribute| attribute == "filter=lfs");
        if filters_lfs {
            rules.push(LfsAttributeRule {
                attributes_file: attributes_file.to_path_buf(),
                line_number: index + 1,
                pattern,
                raw: line.to_owned(),
            });
        }
    }
    rules
}

/// Split the pattern field (which may be quoted) from the attribute list.
fn split_pattern(line: &str) -> Option<(String, &str)> {
    if let Some(rest) = line.strip_prefix('"') {
        let mut pattern = String::new();
        let mut chars = rest.char_indices();
        while let Some((offset, ch)) = chars.next() {
            match ch {
                '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        pattern.push(escaped);
                    }
                }
                '"' => {
                    let tail = &rest[offset + ch.len_utf8()..];
                    return Some((pattern, tail));
                }
                other => pattern.push(other),
            }
        }
        None
    } else {
        let trimmed = line.trim_start();
        let mut split_at = trimmed.len();
        for (offset, ch) in trimmed.char_indices() {
            if ch.is_whitespace() {
                split_at = offset;
                break;
            }
        }
        let pattern = trimmed[..split_at].to_owned();
        let rest = &trimmed[split_at..];
        Some((pattern, rest))
    }
}

/// Read the first bytes of a file and test for the Git LFS pointer header.
pub fn is_lfs_pointer_bytes(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let end = bytes
        .iter()
        .position(|&byte| byte == b'\n' || byte == b'\r')
        .unwrap_or(bytes.len());
    bytes[..end] == *LFS_POINTER_HEADER.as_bytes()
}

/// Return true when `path` starts with the Git LFS pointer header.
pub fn is_lfs_pointer_file(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut header = Vec::with_capacity(64);
    let mut file = file.take(64);
    if file.read_to_end(&mut header).is_err() {
        return false;
    }
    is_lfs_pointer_bytes(&header)
}

/// Scan `repo` recursively for files whose first line is the LFS pointer header.
///
/// `.git` directories are skipped. Paths are relative to `repo` and sorted.
/// Unreadable files and nested directories are ignored.
pub fn find_pointer_files(repo: &Path) -> Result<Vec<PathBuf>, LfsError> {
    let entries = fs::read_dir(repo).map_err(|error| LfsError::Io {
        context: "scan Git LFS pointer files",
        path: Some(repo.to_path_buf()),
        message: error.to_string(),
    })?;
    let mut pointers = Vec::new();
    walk_pointers(repo, entries, &mut pointers);
    pointers.sort();
    Ok(pointers)
}

fn walk_pointers(repo: &Path, entries: fs::ReadDir, pointers: &mut Vec<PathBuf>) {
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let Ok(file_type) = fs::symlink_metadata(&path).map(|meta| meta.file_type()) else {
            continue;
        };
        if file_type.is_dir() {
            if let Ok(child_entries) = fs::read_dir(&path) {
                walk_pointers(repo, child_entries, pointers);
            }
        } else if file_type.is_file() && is_lfs_pointer_file(&path) {
            let relative = path.strip_prefix(repo).unwrap_or(&path).to_path_buf();
            pointers.push(relative);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filter_lfs_rules_and_ignores_comments_macros_and_negations() {
        let text = "\u{feff}# header\n\
                    *.bin filter=lfs diff=lfs merge=lfs -text\n\
                    [attr]lfs filter=lfs\n\
                    !keep.txt filter=lfs\n\
                    -filter=lfs\n\
                    text/*.md -filter=lfs\n\
                    \"with space.txt\" filter=lfs\n\
                    *.png diff=lfs\n\
                    sub/**/*.psd filter=lfs -text\n";
        let rules = parse_gitattributes(Path::new("nested/.gitattributes"), text);
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].pattern, "*.bin");
        assert_eq!(rules[0].line_number, 2);
        assert_eq!(rules[0].attributes_file, Path::new("nested/.gitattributes"));
        assert_eq!(rules[1].pattern, "!keep.txt");
        assert_eq!(rules[1].line_number, 4);
        assert_eq!(rules[2].pattern, "with space.txt");
        assert_eq!(rules[2].line_number, 7);
        assert_eq!(rules[3].pattern, "sub/**/*.psd");
        assert_eq!(rules[3].line_number, 9);
    }

    #[test]
    fn pointer_header_detection_handles_bom_crlf_and_content() {
        assert!(is_lfs_pointer_bytes(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 3\n"
        ));
        assert!(is_lfs_pointer_bytes(
            b"\xef\xbb\xbfversion https://git-lfs.github.com/spec/v1\r\noid sha256:abc\r\n"
        ));
        assert!(!is_lfs_pointer_bytes(
            b"version https://git-lfs.github.com/spec/v2\noid sha256:abc\n"
        ));
        assert!(!is_lfs_pointer_bytes(b"hello world\n"));
        assert!(!is_lfs_pointer_bytes(b""));
    }
}
