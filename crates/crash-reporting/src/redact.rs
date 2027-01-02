//! 日志 / 崩溃报告脱敏规则。
//!
//! 脱敏采用纯字符串扫描（无正则依赖），固定顺序：
//! 1. PEM 私钥块：`-----BEGIN ... PRIVATE KEY-----` 到对应 `-----END ...
//!    PRIVATE KEY-----` 整段替换为 `<redacted>`；未闭合块从 BEGIN 行替换到
//!    文本末尾（避免只打码一半泄漏密钥体）。
//! 2. URL userinfo：`scheme://user:pass@host/...` → `scheme://***@host/...`
//!    （与 `crates/git-engine` 的 `redact_url_credentials` 语义一致）。
//! 3. `Authorization` 头：保留头名、分隔符与认证 scheme，值替换为
//!    `<redacted>`（Bearer / Basic / Token，大小写不敏感；支持引号值）。
//! 4. 常见 token 前缀：前缀后的 token 体（`[A-Za-z0-9_-]+`）替换为
//!    `<redacted>`；前缀列表可配置。
//! 5. 敏感键值：`password` / `passwd` / `passphrase` / `token` / `secret` /
//!    `api_key` / `apikey` / `api-key` / `credential` / `credentials` /
//!    `private_key`（大小写不敏感，支持 `=` 与 `:`、引号值、JSON 风格、
//!    `DB_PASSWORD=` 这类带前缀环境变量名）；键名列表可配置。

/// 默认 token 前缀（区分大小写）。
pub const DEFAULT_TOKEN_PREFIXES: &[&str] = &[
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "sk-",
    "AKIA",
    "ASIA",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "npm_",
    "pypi-",
    "AIza",
];

/// 默认敏感键名（匹配时忽略 ASCII 大小写）。
pub const DEFAULT_SENSITIVE_KEYS: &[&str] = &[
    "private_key",
    "passphrase",
    "credentials",
    "credential",
    "api_key",
    "api-key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
];

/// 可配置脱敏器。
///
/// 结构性规则（PEM 私钥块、URL 凭据、`Authorization` 头）始终生效；token
/// 前缀与敏感键名列表可整体替换或追加。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redactor {
    token_prefixes: Vec<String>,
    sensitive_keys: Vec<String>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    /// 使用默认规则构造脱敏器。
    pub fn new() -> Self {
        Self {
            token_prefixes: normalize_rules(DEFAULT_TOKEN_PREFIXES.iter().copied()),
            sensitive_keys: normalize_sensitive_keys(DEFAULT_SENSITIVE_KEYS.iter().copied()),
        }
    }

    /// 替换 token 前缀列表（不再包含默认前缀；如需保留请用
    /// [`Redactor::with_extra_token_prefixes`]）。
    pub fn with_token_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.token_prefixes = normalize_rules(prefixes.into_iter().map(Into::into));
        self
    }

    /// 在默认（或当前）token 前缀基础上追加自定义前缀。
    pub fn with_extra_token_prefixes<I, S>(mut self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut all = self.token_prefixes;
        all.extend(prefixes.into_iter().map(Into::into));
        self.token_prefixes = normalize_rules(all);
        self
    }

    /// 替换敏感键名列表（不再包含默认键名）。
    pub fn with_sensitive_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.sensitive_keys = normalize_sensitive_keys(keys.into_iter().map(Into::into));
        self
    }

    /// 在当前敏感键名基础上追加自定义键名。
    pub fn with_extra_sensitive_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut all = self.sensitive_keys;
        all.extend(keys.into_iter().map(Into::into));
        self.sensitive_keys = normalize_sensitive_keys(all);
        self
    }

    /// 当前生效的 token 前缀（按长度降序、已去重）。
    pub fn token_prefixes(&self) -> &[String] {
        &self.token_prefixes
    }

    /// 当前生效的敏感键名（已归一化为 ASCII 小写，按长度降序、已去重）。
    pub fn sensitive_keys(&self) -> &[String] {
        &self.sensitive_keys
    }

    /// 对文本应用全部脱敏规则，返回脱敏后的文本。
    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let text = redact_pem_blocks(text);
        let text = redact_url_credentials(&text);
        let text = redact_authorization_headers(&text);
        let text = self.redact_token_prefixes(&text);
        self.redact_sensitive_keys(&text)
    }

    fn redact_token_prefixes(&self, text: &str) -> String {
        if self.token_prefixes.is_empty() {
            return text.to_string();
        }
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < bytes.len() {
            if is_left_boundary(bytes, i) {
                let rest = &text[i..];
                let matched = self
                    .token_prefixes
                    .iter()
                    .find(|prefix| rest.starts_with(prefix.as_str()));
                if let Some(prefix) = matched {
                    let body_start = i + prefix.len();
                    let mut end = body_start;
                    while end < bytes.len() && is_token_body_byte(bytes[end]) {
                        end += 1;
                    }
                    if end > body_start {
                        out.push_str("<redacted>");
                        i = end;
                        continue;
                    }
                }
            }
            let len = utf8_char_len(bytes[i]);
            let end = (i + len).min(bytes.len());
            out.push_str(&text[i..end]);
            i = end;
        }
        out
    }

    fn redact_sensitive_keys(&self, text: &str) -> String {
        if self.sensitive_keys.is_empty() {
            return text.to_string();
        }
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < bytes.len() {
            if is_left_boundary(bytes, i)
                && let Some((new_i, replacement)) = self.try_redact_sensitive_key(text, i)
            {
                out.push_str(&replacement);
                i = new_i;
                continue;
            }
            let len = utf8_char_len(bytes[i]);
            let end = (i + len).min(bytes.len());
            out.push_str(&text[i..end]);
            i = end;
        }
        out
    }

    fn try_redact_sensitive_key(&self, text: &str, i: usize) -> Option<(usize, String)> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        for key in &self.sensitive_keys {
            let key_len = key.len();
            if i + key_len > len || !bytes[i..i + key_len].eq_ignore_ascii_case(key.as_bytes()) {
                continue;
            }
            let mut j = i + key_len;
            // 允许 JSON 风格 `"password": "..."` 的闭合引号。
            if j < len && matches!(bytes[j], b'"' | b'\'') {
                j += 1;
            }
            while j < len && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j >= len || !matches!(bytes[j], b'=' | b':') {
                continue;
            }
            j += 1;
            while j < len && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            let value_start = j;
            if value_start >= len {
                continue;
            }
            if matches!(bytes[value_start], b'"' | b'\'') {
                let quote = bytes[value_start];
                let mut k = value_start + 1;
                let mut closing = None;
                while k < len {
                    if bytes[k] == b'\\' && k + 1 < len {
                        k += 2;
                        continue;
                    }
                    if bytes[k] == quote {
                        closing = Some(k);
                        break;
                    }
                    if matches!(bytes[k], b'\n' | b'\r') {
                        break;
                    }
                    k += 1;
                }
                match closing {
                    Some(close) => {
                        if close == value_start + 1 {
                            // 空值没有秘密，原样保留。
                            return None;
                        }
                        let mut replacement = String::with_capacity(close - i + 1);
                        replacement.push_str(&text[i..=value_start]);
                        replacement.push_str("<redacted>");
                        replacement.push(quote as char);
                        return Some((close + 1, replacement));
                    }
                    None => {
                        // 未闭合引号：把值一直打码到行尾，避免漏掉后半段。
                        let mut end = value_start + 1;
                        while end < len && !matches!(bytes[end], b'\n' | b'\r') {
                            end += 1;
                        }
                        let mut replacement = String::with_capacity(end - i);
                        replacement.push_str(&text[i..=value_start]);
                        replacement.push_str("<redacted>");
                        return Some((end, replacement));
                    }
                }
            }
            let mut end = value_start;
            while end < len && !is_value_delimiter(bytes[end]) {
                end += 1;
            }
            if end > value_start {
                let mut replacement = String::with_capacity(end - i);
                replacement.push_str(&text[i..value_start]);
                replacement.push_str("<redacted>");
                return Some((end, replacement));
            }
        }
        None
    }
}

/// 使用默认规则脱敏文本（等价于 `Redactor::default().redact(text)`）。
pub fn redact(text: &str) -> String {
    Redactor::default().redact(text)
}

fn normalize_rules<I>(rules: I) -> Vec<String>
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    let mut out: Vec<String> = rules
        .into_iter()
        .map(Into::into)
        .map(|rule: String| rule.trim().to_string())
        .filter(|rule| !rule.is_empty())
        .collect();
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out.dedup();
    out
}

fn normalize_sensitive_keys<I>(keys: I) -> Vec<String>
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    normalize_rules(
        keys.into_iter()
            .map(Into::into)
            .map(|key: String| key.to_ascii_lowercase()),
    )
}

fn is_left_boundary(bytes: &[u8], i: usize) -> bool {
    i == 0 || !bytes[i - 1].is_ascii_alphanumeric()
}

fn is_token_body_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn is_value_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'&'
            | b','
            | b';'
            | b')'
            | b']'
            | b'}'
            | b'"'
            | b'\''
            | b'<'
            | b'>'
            | b'#'
    )
}

fn utf8_char_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

fn find_line_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
        i += 1;
    }
    i
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn redact_pem_blocks(text: &str) -> String {
    const BEGIN: &[u8] = b"-----BEGIN ";
    const END: &[u8] = b"-----END ";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(BEGIN) {
            let header_end = find_line_end(bytes, i);
            let header = &text[i..header_end];
            if header.contains("PRIVATE KEY-----") {
                let mut search = header_end;
                let mut end_pos = None;
                while search < bytes.len() {
                    let Some(rel) = find_subslice(&bytes[search..], END) else {
                        break;
                    };
                    let abs = search + rel;
                    let line_end = find_line_end(bytes, abs);
                    let end_line = &text[abs..line_end];
                    if let Some(marker) = end_line.find("PRIVATE KEY-----") {
                        end_pos = Some(abs + marker + "PRIVATE KEY-----".len());
                        break;
                    }
                    search = line_end;
                    if search < bytes.len() && bytes[search] == b'\r' {
                        search += 1;
                    }
                    if search < bytes.len() && bytes[search] == b'\n' {
                        search += 1;
                    }
                }
                out.push_str("<redacted>");
                i = end_pos.unwrap_or(bytes.len());
                continue;
            }
        }
        let len = utf8_char_len(bytes[i]);
        let end = (i + len).min(bytes.len());
        out.push_str(&text[i..end]);
        i = end;
    }
    out
}

fn redact_url_credentials(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"://") {
            out.push_str("://");
            i += 3;
            let start = i;
            let mut at = None;
            while i < bytes.len() && !is_authority_delimiter(bytes[i]) {
                if bytes[i] == b'@' {
                    at = Some(i);
                }
                i += 1;
            }
            match at {
                Some(at) => {
                    out.push_str("***@");
                    out.push_str(&text[at + 1..i]);
                }
                None => out.push_str(&text[start..i]),
            }
        } else {
            let len = utf8_char_len(bytes[i]);
            let end = (i + len).min(bytes.len());
            out.push_str(&text[i..end]);
            i = end;
        }
    }
    out
}

fn is_authority_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'/' | b'?'
            | b'#'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'<'
            | b'>'
            | b')'
            | b']'
            | b'}'
    )
}

fn starts_with_ignore_ascii_case(text: &str, needle: &str) -> bool {
    let haystack = text.as_bytes();
    let needle = needle.as_bytes();
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn redact_authorization_headers(text: &str) -> String {
    const KEY: &str = "authorization";
    const SCHEMES: &[&str] = &["bearer", "basic", "token"];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if is_left_boundary(bytes, i)
            && starts_with_ignore_ascii_case(&text[i..], KEY)
            && let Some((new_i, replacement)) = parse_authorization(text, i, KEY.len(), SCHEMES)
        {
            out.push_str(&replacement);
            i = new_i;
            continue;
        }
        let len = utf8_char_len(bytes[i]);
        let end = (i + len).min(bytes.len());
        out.push_str(&text[i..end]);
        i = end;
    }
    out
}

fn parse_authorization(
    text: &str,
    start: usize,
    key_len: usize,
    schemes: &[&str],
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut j = start + key_len;
    while j < len && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j >= len || bytes[j] != b':' {
        return None;
    }
    j += 1;
    let value_prefix_end = {
        let mut k = j;
        while k < len && matches!(bytes[k], b' ' | b'\t') {
            k += 1;
        }
        k
    };
    let mut value_start = value_prefix_end;
    for scheme in schemes {
        if starts_with_ignore_ascii_case(&text[value_start..], scheme) {
            let after_scheme = value_start + scheme.len();
            if after_scheme < len && matches!(bytes[after_scheme], b' ' | b'\t') {
                let mut k = after_scheme;
                while k < len && matches!(bytes[k], b' ' | b'\t') {
                    k += 1;
                }
                value_start = k;
                break;
            }
        }
    }
    if value_start >= len || matches!(bytes[value_start], b'\r' | b'\n') {
        return None;
    }
    let mut replacement = String::with_capacity(value_start - start + 32);
    replacement.push_str(&text[start..value_start]);
    if matches!(bytes[value_start], b'"' | b'\'') {
        let quote = bytes[value_start];
        let mut k = value_start + 1;
        while k < len && bytes[k] != quote && !matches!(bytes[k], b'\r' | b'\n') {
            k += 1;
        }
        if k == value_start + 1 {
            return None;
        }
        replacement.push(quote as char);
        replacement.push_str("<redacted>");
        let end = if k < len && bytes[k] == quote {
            k + 1
        } else {
            k
        };
        if k < len && bytes[k] == quote {
            replacement.push(quote as char);
        }
        return Some((end, replacement));
    }
    let mut end = value_start;
    while end < len && !is_value_delimiter(bytes[end]) {
        end += 1;
    }
    if end == value_start {
        return None;
    }
    replacement.push_str("<redacted>");
    Some((end, replacement))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_credentials_and_keeps_plain_urls() {
        assert_eq!(
            redact("fetch https://alice:hunter2@github.com/org/repo.git now"),
            "fetch https://***@github.com/org/repo.git now"
        );
        assert_eq!(
            redact("ssh://deploy:pem@host:2222/path"),
            "ssh://***@host:2222/path"
        );
        assert_eq!(
            redact("see https://example.com/a?b=1#c and mail a@b.com"),
            "see https://example.com/a?b=1#c and mail a@b.com"
        );
        assert_eq!(
            redact("one https://u1:p1@a.test/x two https://u2:p2@b.test/y"),
            "one https://***@a.test/x two https://***@b.test/y"
        );
        assert_eq!(
            redact("(https://user:pass@host/path)"),
            "(https://***@host/path)"
        );
    }

    #[test]
    fn redacts_authorization_headers() {
        assert_eq!(
            redact("Authorization: Bearer ghp_1234567890abcdefghijklmnop"),
            "Authorization: Bearer <redacted>"
        );
        assert_eq!(
            redact("authorization: bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"),
            "authorization: bearer <redacted>"
        );
        assert_eq!(
            redact("Proxy-Authorization: Basic dXNlcjpwYXNz"),
            "Proxy-Authorization: Basic <redacted>"
        );
        assert_eq!(
            redact("Authorization: Token abc.def-123_456"),
            "Authorization: Token <redacted>"
        );
        assert_eq!(
            redact(r#"Authorization: Bearer "quoted secret value" next"#),
            r#"Authorization: Bearer "<redacted>" next"#
        );
        assert_eq!(
            redact("Authorization header missing colon stays"),
            "Authorization header missing colon stays"
        );
    }

    #[test]
    fn redacts_default_token_prefixes_and_preserves_context() {
        let cases = [
            ("ghp_abcdefghijklmnopqrstuvwxyz0123456789", "ghp_"),
            ("gho_abcdefghijklmnopqrstuvwxyz0123456789", "gho_"),
            ("ghu_abcdefghijklmnopqrstuvwxyz0123456789", "ghu_"),
            ("ghs_abcdefghijklmnopqrstuvwxyz0123456789", "ghs_"),
            ("ghr_abcdefghijklmnopqrstuvwxyz0123456789", "ghr_"),
            ("github_pat_11ABCDEFG0abcdefghijklmnop", "github_pat_"),
            ("sk-proj-abcdefghijklmnopqrstuvwxyz", "sk-"),
            ("AKIAIOSFODNN7EXAMPLE", "AKIA"),
            ("ASIAIOSFODNN7EXAMPLE", "ASIA"),
            ("glpat-abcdefghijklmnopqrst", "glpat-"),
            ("xoxb-1234567890-abcdefghij", "xoxb-"),
            ("npm_abcdefghijklmnopqrstuvwxyz", "npm_"),
            ("AIzaSyA1234567890abcdefghijklmnop", "AIza"),
        ];
        for (secret, prefix) in cases {
            let text = format!("before {secret} after");
            let out = redact(&text);
            assert_eq!(out, "before <redacted> after", "prefix {prefix}");
            assert!(!out.contains(secret));
        }
        // 前缀出现在单词内部不算 token 起点。
        assert_eq!(
            redact("use task-runner for this"),
            "use task-runner for this"
        );
        assert_eq!(
            redact("tokens: ghp_aaa123 and sk-bbb456 done"),
            "tokens: <redacted> and <redacted> done"
        );
    }

    #[test]
    fn redacts_sensitive_key_values_in_many_shapes() {
        assert_eq!(redact("password=hunter2"), "password=<redacted>");
        assert_eq!(redact("token=abc123 next"), "token=<redacted> next");
        assert_eq!(redact("secret=s3cr3t;"), "secret=<redacted>;");
        assert_eq!(redact("api_key=key123&x=1"), "api_key=<redacted>&x=1");
        assert_eq!(redact("credential=cred456"), "credential=<redacted>");
        assert_eq!(
            redact(r#"{"password": "hunter2", "user": "alice"}"#),
            r#"{"password": "<redacted>", "user": "alice"}"#
        );
        assert_eq!(
            redact("password = 'quoted secret'"),
            "password = '<redacted>'"
        );
        assert_eq!(
            redact("DB_PASSWORD=hunter2 ACCESS_TOKEN=tok123"),
            "DB_PASSWORD=<redacted> ACCESS_TOKEN=<redacted>"
        );
        assert_eq!(
            redact("https://example.com/cb?token=abc123&state=ok"),
            "https://example.com/cb?token=<redacted>&state=ok"
        );
        assert_eq!(
            redact("password=hunter2\nnext line"),
            "password=<redacted>\nnext line"
        );
        assert_eq!(redact("password="), "password=");
        assert_eq!(redact("password reset required"), "password reset required");
        assert_eq!(redact("mytoken=visible"), "mytoken=visible");
    }

    #[test]
    fn redacts_pem_private_key_blocks_entirely() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecretkeymaterial\nmorebase64line==\n-----END RSA PRIVATE KEY-----";
        let text = format!("before\n{pem}\nafter");
        let out = redact(&text);
        assert_eq!(out, "before\n<redacted>\nafter");
        for forbidden in [
            "BEGIN RSA PRIVATE KEY",
            "MIIEowIBAAKCAQEAsecretkeymaterial",
            "morebase64line==",
            "END RSA PRIVATE KEY",
        ] {
            assert!(!out.contains(forbidden), "leaked {forbidden}");
        }

        let ec =
            "-----BEGIN EC PRIVATE KEY-----\r\nMHcCAQEEIsecret\r\n-----END EC PRIVATE KEY-----\r\n";
        let out = redact(&format!("key: {ec}tail"));
        assert_eq!(out, "key: <redacted>\r\ntail");
        assert!(!out.contains("MHcCAQEEIsecret"));

        let open_ssh = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(redact(open_ssh), "<redacted>");

        let pkcs8 = "-----BEGIN ENCRYPTED PRIVATE KEY-----\nMIIFHzBJBgkqhkiG9w0BBQ0w\n-----END ENCRYPTED PRIVATE KEY-----";
        assert_eq!(redact(pkcs8), "<redacted>");

        let bare = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----";
        assert_eq!(redact(bare), "<redacted>");
    }

    #[test]
    fn redacts_unterminated_pem_private_key_to_end() {
        let out = redact("start\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecret\nmore");
        assert_eq!(out, "start\n<redacted>");
        assert!(!out.contains("secret"));
    }

    #[test]
    fn keeps_non_private_pem_blocks() {
        let cert = "-----BEGIN CERTIFICATE-----\nMIIBcertificatebody\n-----END CERTIFICATE-----";
        assert_eq!(redact(cert), cert);
    }

    #[test]
    fn mixed_text_removes_every_secret_and_keeps_context() {
        let text = concat!(
            "user alice ran fetch from https://alice:hunter2@example.com/repo.git ",
            "with token=ghp_abcdefghijklmnopqrstuvwxyz0123456789 ",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig ",
            "password=hunter2 api_key=key-123 credential=cred-456 code=ok ",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAsecret\n-----END RSA PRIVATE KEY----- done"
        );
        let out = redact(text);
        for secret in [
            "hunter2",
            "alice:hunter2",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "eyJhbGciOiJIUzI1NiJ9.payload.sig",
            "key-123",
            "cred-456",
            "MIIEowIBAAKCAQEAsecret",
        ] {
            assert!(!out.contains(secret), "secret leaked: {secret}");
        }
        for context in [
            "user alice ran fetch",
            "https://***@example.com/repo.git",
            "token=<redacted>",
            "Authorization: Bearer <redacted>",
            "password=<redacted>",
            "api_key=<redacted>",
            "credential=<redacted>",
            "code=ok",
            "done",
        ] {
            assert!(out.contains(context), "context missing: {context}\n{out}");
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let text = concat!(
            "https://u:p@host/x password=hunter2 token=abc ",
            "Authorization: Bearer secret-token ghp_abcdef123456 ",
            "-----BEGIN RSA PRIVATE KEY-----\nkeybody\n-----END RSA PRIVATE KEY-----"
        );
        let once = redact(text);
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn custom_token_prefixes_and_sensitive_keys_are_configurable() {
        let custom = Redactor::new()
            .with_extra_token_prefixes(["bosktok_"])
            .with_extra_sensitive_keys(["passcode"]);
        let out = custom.redact("bosktok_abcdef123456 passcode=9876 ghp_abc123");
        assert_eq!(out, "<redacted> passcode=<redacted> <redacted>");
        assert!(out.contains("passcode=<redacted>"));

        let only = Redactor::new()
            .with_token_prefixes(["MY_"])
            .with_sensitive_keys(["pin"]);
        assert_eq!(
            only.redact("MY_abcdef ghp_abcdef pin=1234 password=visible"),
            "<redacted> ghp_abcdef pin=<redacted> password=visible"
        );
        // 结构性规则仍生效。
        assert_eq!(
            only.redact("https://u:p@host/x Authorization: Bearer tok"),
            "https://***@host/x Authorization: Bearer <redacted>"
        );
    }

    #[test]
    fn handles_unicode_around_secrets() {
        let out = redact("中文上下文 password=秘密123 后文 https://用户:密码@例子.测试/路径");
        assert_eq!(
            out,
            "中文上下文 password=<redacted> 后文 https://***@例子.测试/路径"
        );
    }

    #[test]
    fn empty_and_plain_text_unchanged() {
        assert_eq!(redact(""), "");
        assert_eq!(
            redact("ordinary log line target=ok"),
            "ordinary log line target=ok"
        );
    }
}
