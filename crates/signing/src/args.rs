//! Signing argv helpers shared by git-write and UI dry-run previews.

/// Extra `git commit` arguments for a per-commit signing override.
///
/// - `None`: follow git config (`commit.gpgsign` / `gpg.format`), add nothing;
/// - `Some(true)`: force signing with `-S`;
/// - `Some(false)`: disable signing for this commit with `--no-gpg-sign`.
pub fn commit_sign_args(sign: Option<bool>) -> Vec<String> {
    match sign {
        None => Vec::new(),
        Some(true) => vec!["-S".to_owned()],
        Some(false) => vec!["--no-gpg-sign".to_owned()],
    }
}

/// Extra `git tag` arguments for a signed annotated tag (`-s`).
///
/// The flag is only valid with an annotated tag message; callers must validate
/// that a lightweight tag is not marked signed.
pub fn tag_sign_args(sign: bool) -> Vec<String> {
    if sign {
        vec!["-s".to_owned()]
    } else {
        Vec::new()
    }
}
