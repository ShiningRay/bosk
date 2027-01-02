//! SHA-256 哈希与 `*.sha256` / `SHA256SUMS` 文本解析。

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::Path,
};

use ring::digest::{Context, SHA256, digest};

/// 计算字节切片的 SHA-256，返回小写 hex。
pub fn sha256_bytes(data: &[u8]) -> String {
    hex_lower(digest(&SHA256, data).as_ref())
}

/// 流式读取并计算 SHA-256，返回小写 hex。
pub fn sha256_reader<R: Read>(mut reader: R) -> io::Result<String> {
    let mut ctx = Context::new(&SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex_lower(ctx.finish().as_ref()))
}

/// 流式计算文件 SHA-256，返回小写 hex。
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(File::open(path)?)
}

/// 字节转小写 hex 字符串。
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// 字节转大写 hex 字符串（用于 minisign key id 显示）。
pub fn hex_upper(bytes: &[u8]) -> String {
    hex_lower(bytes).to_ascii_uppercase()
}

/// 解析 hex 字符串为字节数组（忽略空白，要求偶数长度且全部为 hex 字符）。
pub fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.len().is_multiple_of(2) || !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = Vec::with_capacity(compact.len() / 2);
    let bytes = compact.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// 规范化 SHA-256 字段：支持裸 64 hex 或 `sha256:<hex>` 前缀，返回小写 hex。
pub fn normalize_sha256(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let hex_part = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed)
        .trim();
    if hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex_part.to_ascii_lowercase())
    } else {
        None
    }
}

/// 解析 `sha256sum` / `SHA256SUMS` 格式文本：`<64hex>  <name>` 或 `<64hex> *<name>`。
/// 同时把去掉目录前缀的文件名也作为索引键，方便 release 扁平资产匹配。
pub fn parse_sha256sums(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((hex_part, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let Some(hash) = normalize_sha256(hex_part) else {
            continue;
        };
        let name = rest
            .trim_start()
            .strip_prefix('*')
            .unwrap_or(rest.trim_start());
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        map.entry(name.to_string()).or_insert_with(|| hash.clone());
        let base = name.rsplit('/').next().unwrap_or(name);
        let base = base.rsplit('\\').next().unwrap_or(base);
        map.entry(base.to_string()).or_insert(hash);
    }
    map
}

/// 解析单文件 `.sha256` 内容（可能只有一行 `<hex>  <name>` 或纯 hex 字符串）。
pub fn parse_single_sha256(text: &str) -> Option<String> {
    if let Some(h) = normalize_sha256(text) {
        return Some(h);
    }
    let first = text.lines().next().unwrap_or("").trim();
    let token = first.split_whitespace().next().unwrap_or("");
    normalize_sha256(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector_and_parsing() {
        // FIPS 180-4 经典向量 "abc"。
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_reader(&b"abc"[..]).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(normalize_sha256("SHA256:BA78"), None);
        let sums = parse_sha256sums(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  bosk-a.zip\n\
             ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad *bosk-b.zip\r\n",
        );
        assert!(sums.contains_key("bosk-a.zip"));
        assert!(sums.contains_key("bosk-b.zip"));
        assert_eq!(
            parse_single_sha256(
                "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  bosk-a.zip"
            )
            .as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }
}
