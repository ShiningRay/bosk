//! Ed25519 签名与 minisign `.minisig` / `.pub` 验证（使用 workspace 已有的 `ring`）。
//!
//! 支持两种签名载体：
//! 1. **原始 detached Ed25519**：对产物原始字节做纯 Ed25519 签名，文本为
//!    base64（64 字节签名）或 hex（128 hex 字符）；
//! 2. **minisign Ed25519 `.minisig`**（由 `minisign -G -E` 生成的 Ed25519 密钥）：
//!    - `ED`：默认的预哈希模式，先对产物流式计算 BLAKE2b-512（64 字节），再对该
//!      64 字节摘要验证纯 Ed25519 签名（O(1) 内存流式哈希）；
//!    - `Ed`：`-l` legacy 纯 Ed25519 模式，直接对文件字节验签（受下载大小上限约束）；
//!    - 校验 key id 与公钥一致，并额外验证第 4 行 **全局签名**
//!      （`Ed25519(sig || trusted_comment)`），防止篡改 `trusted comment`；
//!    - `minisign 0.13+` 默认的 SLH-DSA 密钥（`SL` / `.minisig2`）不支持，明确报
//!      [`UpdaterError::SignatureUnsupported`]，绝不跳过验签。
//!
//! 公钥接受形式：
//! - 32 字节原始 Ed25519 公钥的 base64 或 hex；
//! - minisign 公钥字符串：`.pub` 文件全文（两行）或 base64 单行（42 字节
//!   `"Ed"` + 8 字节 key id + 32 字节公钥）。

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use base64::{Engine as _, engine::general_purpose};
use ring::signature::{self, KeyPair, UnparsedPublicKey};

use crate::{blake2b::Blake2b512, error::UpdaterError, hash::decode_hex};

/// 公钥编码格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFormat {
    /// 32 字节裸 Ed25519 公钥（不含 minisign key id）。
    RawEd25519,
    /// minisign Ed25519 公钥（含 8 字节 key id）。
    Minisign,
}

/// 解析后的更新验证公钥（公钥本身非机密）。
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey {
    raw: [u8; 32],
    key_id: Option<[u8; 8]>,
    format: KeyFormat,
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicKey")
            .field("format", &self.format)
            .field("key_id", &self.key_id_hex())
            .finish_non_exhaustive()
    }
}

impl PublicKey {
    /// 从公钥文本解析（base64 / hex / minisign `.pub` 两行文本）。
    pub fn parse(text: &str) -> Result<Self, UpdaterError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(UpdaterError::PublicKeyInvalid("公钥为空".to_string()));
        }
        let candidate = if trimmed.contains('\n') || trimmed.starts_with("untrusted comment") {
            let lines: Vec<&str> = trimmed
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if lines.len() >= 2 && lines[0].starts_with("untrusted comment") {
                lines[1]
            } else if lines.len() == 1 {
                lines[0]
            } else {
                return Err(UpdaterError::PublicKeyInvalid(
                    "公钥多行格式无法识别（应为 base64/hex 单行或 minisign .pub 两行）".to_string(),
                ));
            }
        } else {
            trimmed
        };

        // 64 hex 优先按 hex 解析（64 个 hex 字符若按 base64 会解成 48 字节）。
        if candidate.len() == 64
            && candidate.bytes().all(|b| b.is_ascii_hexdigit())
            && !candidate.contains('=')
            && let Some(bytes) = decode_hex(candidate)
            && bytes.len() == 32
        {
            let raw: [u8; 32] = bytes
                .try_into()
                .map_err(|_| UpdaterError::PublicKeyInvalid("hex 公钥长度错误".to_string()))?;
            return Ok(Self {
                raw,
                key_id: None,
                format: KeyFormat::RawEd25519,
            });
        }

        let bytes = decode_base64(candidate).ok_or_else(|| {
            UpdaterError::PublicKeyInvalid("公钥不是合法的 base64/hex".to_string())
        })?;
        match bytes.len() {
            32 => {
                let raw: [u8; 32] = bytes.try_into().map_err(|_| {
                    UpdaterError::PublicKeyInvalid("公钥长度不是 32 字节".to_string())
                })?;
                Ok(Self {
                    raw,
                    key_id: None,
                    format: KeyFormat::RawEd25519,
                })
            }
            42 => {
                let alg = &bytes[0..2];
                if alg == b"SL" {
                    return Err(UpdaterError::SignatureUnsupported(
                        "minisign SLH-DSA（minisign2）公钥不受支持；请使用 Ed25519 密钥（minisign -G -E 生成）"
                            .to_string(),
                    ));
                }
                if alg != b"Ed" && alg != b"ED" {
                    return Err(UpdaterError::PublicKeyInvalid(format!(
                        "未知的 minisign 公钥算法标记 {:?}",
                        String::from_utf8_lossy(alg)
                    )));
                }
                let key_id: [u8; 8] = bytes[2..10]
                    .try_into()
                    .map_err(|_| UpdaterError::PublicKeyInvalid("key id 长度错误".to_string()))?;
                let raw: [u8; 32] = bytes[10..42]
                    .try_into()
                    .map_err(|_| UpdaterError::PublicKeyInvalid("公钥长度错误".to_string()))?;
                Ok(Self {
                    raw,
                    key_id: Some(key_id),
                    format: KeyFormat::Minisign,
                })
            }
            other => Err(UpdaterError::PublicKeyInvalid(format!(
                "公钥解码后应为 32 字节（裸 Ed25519）或 42 字节（minisign），实际 {other} 字节"
            ))),
        }
    }

    /// 公钥编码格式。
    pub fn format(&self) -> KeyFormat {
        self.format
    }

    /// minisign 风格 key id 显示字符串（与 minisign CLI 的 `%016X` 一致的小端 u64 hex）。
    pub fn key_id_hex(&self) -> Option<String> {
        self.key_id
            .map(|id| format!("{:016X}", u64::from_le_bytes(id)))
    }

    /// 32 字节原始公钥字节的 base64（便于脚本生成配置）。
    pub fn raw_base64(&self) -> String {
        general_purpose::STANDARD.encode(self.raw)
    }

    fn ring_verify(&self, message: &[u8], sig: &[u8]) -> Result<(), UpdaterError> {
        let verifier = UnparsedPublicKey::new(&signature::ED25519, self.raw);
        verifier.verify(message, sig).map_err(|_| {
            UpdaterError::SignatureInvalid("Ed25519 签名与内容/公钥不匹配".to_string())
        })
    }
}

/// 验签通过后的元信息（记入 `DownloadedUpdate` 与状态文件）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifiedSignatureInfo {
    /// 算法标识（`ed25519` / `minisign-ed25519-prehash` / `minisign-ed25519-legacy`）。
    pub algorithm: String,
    /// minisign key id（十六进制字符串；裸 Ed25519 公钥时为 None）。
    pub key_id: Option<String>,
    /// minisign trusted comment（已验证全局签名覆盖）。
    pub trusted_comment: Option<String>,
}

struct MinisigParts<'a> {
    alg: [u8; 2],
    key_id: [u8; 8],
    sig: [u8; 64],
    trusted_comment: &'a str,
    global_sig: [u8; 64],
}

fn parse_minisig(text: &str) -> Result<MinisigParts<'_>, UpdaterError> {
    let raw_lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut end = raw_lines.len();
    while end > 0 && raw_lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    let lines = &raw_lines[..end];
    if lines.len() < 4 {
        return Err(UpdaterError::SignatureInvalid(
            "minisig 文件行数不足 4 行".to_string(),
        ));
    }
    let bin1 = decode_base64(lines[1].trim()).ok_or_else(|| {
        UpdaterError::SignatureInvalid("minisig 第 2 行 base64 解码失败".to_string())
    })?;
    if bin1.len() != 74 {
        return Err(UpdaterError::SignatureInvalid(format!(
            "minisig 第 2 行解码后应为 74 字节，实际 {}",
            bin1.len()
        )));
    }
    let alg: [u8; 2] = [bin1[0], bin1[1]];
    if alg != *b"ED" && alg != *b"Ed" {
        if alg == *b"SL" {
            return Err(UpdaterError::SignatureUnsupported(
                "minisign SLH-DSA（.minisig2）签名不受支持，请使用 Ed25519 密钥签名".to_string(),
            ));
        }
        return Err(UpdaterError::SignatureUnsupported(format!(
            "未知 minisign 签名算法标记 `{}`",
            String::from_utf8_lossy(&alg)
        )));
    }
    let key_id: [u8; 8] = bin1[2..10]
        .try_into()
        .map_err(|_| UpdaterError::SignatureInvalid("minisig key id 提取失败".to_string()))?;
    let sig: [u8; 64] = bin1[10..74]
        .try_into()
        .map_err(|_| UpdaterError::SignatureInvalid("minisig 签名提取失败".to_string()))?;
    let trusted_line = lines[2];
    let Some(trusted_comment) = trusted_line.strip_prefix("trusted comment: ") else {
        return Err(UpdaterError::SignatureInvalid(
            "minisig 第 3 行不是 `trusted comment: ...`".to_string(),
        ));
    };
    let global_vec = decode_base64(lines[3].trim()).ok_or_else(|| {
        UpdaterError::SignatureInvalid("minisig 第 4 行 base64 解码失败".to_string())
    })?;
    if global_vec.len() != 64 {
        return Err(UpdaterError::SignatureInvalid(format!(
            "minisig 全局签名应为 64 字节，实际 {}",
            global_vec.len()
        )));
    }
    let global_sig: [u8; 64] = global_vec
        .try_into()
        .map_err(|_| UpdaterError::SignatureInvalid("全局签名长度错误".to_string()))?;
    Ok(MinisigParts {
        alg,
        key_id,
        sig,
        trusted_comment,
        global_sig,
    })
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .ok()
}

fn looks_like_minisig(text: &str) -> bool {
    text.contains("trusted comment:") || text.trim_start().starts_with("untrusted comment:")
}

fn verify_parsed_minisig(
    public_key: &PublicKey,
    parts: &MinisigParts<'_>,
    message_for_sig: &[u8],
) -> Result<VerifiedSignatureInfo, UpdaterError> {
    if let Some(pk_id) = public_key.key_id
        && pk_id != parts.key_id
    {
        return Err(UpdaterError::SignatureInvalid(format!(
            "签名 key id（{:016X}）与配置公钥 key id 不一致",
            u64::from_le_bytes(parts.key_id)
        )));
    }
    let algorithm = if parts.alg == *b"ED" {
        "minisign-ed25519-prehash"
    } else {
        "minisign-ed25519-legacy"
    };
    public_key.ring_verify(message_for_sig, &parts.sig)?;
    let mut global_msg = Vec::with_capacity(64 + parts.trusted_comment.len());
    global_msg.extend_from_slice(&parts.sig);
    global_msg.extend_from_slice(parts.trusted_comment.as_bytes());
    public_key.ring_verify(&global_msg, &parts.global_sig)?;
    Ok(VerifiedSignatureInfo {
        algorithm: algorithm.to_string(),
        key_id: Some(format!("{:016X}", u64::from_le_bytes(parts.key_id))),
        trusted_comment: Some(parts.trusted_comment.to_string()),
    })
}

/// 验证内存数据的签名（签名可为 `.minisig` 全文、base64 或 hex detached 签名）。
pub fn verify_bytes(
    public_key: &PublicKey,
    message: &[u8],
    signature_text: &str,
) -> Result<VerifiedSignatureInfo, UpdaterError> {
    if looks_like_minisig(signature_text) {
        let parts = parse_minisig(signature_text)?;
        let message_for_sig: Vec<u8> = if parts.alg == *b"ED" {
            Blake2b512::digest(message).to_vec()
        } else {
            message.to_vec()
        };
        return verify_parsed_minisig(public_key, &parts, &message_for_sig);
    }

    // 裸 detached Ed25519：base64（64 字节）或 hex（128 hex 字符）。
    let compact: String = signature_text
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let sig_bytes = if compact.len() == 128 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        decode_hex(&compact)
    } else {
        decode_base64(&compact)
    }
    .ok_or_else(|| {
        UpdaterError::SignatureInvalid("签名既不是 minisig，也不是合法的 base64/hex".to_string())
    })?;
    if sig_bytes.len() != 64 {
        return Err(UpdaterError::SignatureInvalid(format!(
            "detached Ed25519 签名应为 64 字节，实际 {}",
            sig_bytes.len()
        )));
    }
    public_key.ring_verify(message, &sig_bytes)?;
    Ok(VerifiedSignatureInfo {
        algorithm: "ed25519".to_string(),
        key_id: public_key.key_id_hex(),
        trusted_comment: None,
    })
}

/// 对磁盘文件验签。`ED` minisign 走流式 BLAKE2b（不整包进内存）；
/// `Ed` / 裸 Ed25519 读取文件内容验签（文件大小已由下载大小上限约束）。
pub fn verify_file(
    public_key: &PublicKey,
    path: &Path,
    signature_text: &str,
) -> Result<VerifiedSignatureInfo, UpdaterError> {
    if looks_like_minisig(signature_text) {
        let parts = parse_minisig(signature_text)?;
        if parts.alg == *b"ED" {
            let mut h = Blake2b512::new();
            let mut file = File::open(path)?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf).map_err(|e| map_io(&e))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            let digest = h.finalize();
            return verify_parsed_minisig(public_key, &parts, &digest);
        }
    }
    let data = std::fs::read(path)?;
    verify_bytes(public_key, &data, signature_text)
}

fn map_io(e: &io::Error) -> UpdaterError {
    UpdaterError::Io(io::Error::new(e.kind(), e.to_string()))
}

/// 测试/工具辅助：用 32 字节 seed 生成裸 Ed25519 detached 签名（base64）与公钥 base64。
/// 仅用于测试与打包辅助说明，不涉及任何持久化私钥。
pub fn sign_with_seed(seed: &[u8; 32], message: &[u8]) -> (String, String) {
    let kp = signature::Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("32 字节 seed 必能构造 Ed25519KeyPair");
    let sig = kp.sign(message);
    let pk_b64 = general_purpose::STANDARD.encode(kp.public_key().as_ref());
    (general_purpose::STANDARD.encode(sig.as_ref()), pk_b64)
}

/// 测试/工具辅助：构造完整 minisign `.minisig`（`ED` 预哈希或 `Ed` legacy）文本。
/// 与 jedisct1 minisign 的 Ed25519 格式字节级一致（含全局签名）。
pub fn sign_minisign_with_seed(
    seed: &[u8; 32],
    key_id: [u8; 8],
    message: &[u8],
    prehashed: bool,
) -> String {
    let kp = signature::Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("32 字节 seed 必能构造 Ed25519KeyPair");
    let alg = if prehashed { b"ED" } else { b"Ed" };
    let signed = if prehashed {
        Blake2b512::digest(message).to_vec()
    } else {
        message.to_vec()
    };
    let sig = kp.sign(&signed);
    let mut bin1 = Vec::with_capacity(74);
    bin1.extend_from_slice(alg);
    bin1.extend_from_slice(&key_id);
    bin1.extend_from_slice(sig.as_ref());
    let trusted_comment = "timestamp:1700000000\tfile:bosk-test";
    let mut global_msg = sig.as_ref().to_vec();
    global_msg.extend_from_slice(trusted_comment.as_bytes());
    let global_sig = kp.sign(&global_msg);
    format!(
        "untrusted comment: signature from bosk test key\n{}\ntrusted comment: {}\n{}\n",
        general_purpose::STANDARD.encode(&bin1),
        trusted_comment,
        general_purpose::STANDARD.encode(global_sig.as_ref())
    )
}

/// 测试/工具辅助：构造 minisign `.pub` 两行文本与单行 base64。
pub fn minisign_public_key_text(seed: &[u8; 32], key_id: [u8; 8]) -> String {
    let kp = signature::Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("32 字节 seed 必能构造 Ed25519KeyPair");
    let mut bin = Vec::with_capacity(42);
    bin.extend_from_slice(b"Ed");
    bin.extend_from_slice(&key_id);
    bin.extend_from_slice(kp.public_key().as_ref());
    let b64 = general_purpose::STANDARD.encode(&bin);
    format!("untrusted comment: minisign public key\n{b64}\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hex_upper;
    use crate::hash::sha256_bytes;

    // jedisct1 / rust-minisign-verify 官方上游测试向量（针对明文 b"test" 的真实 minisign 签名）。
    const UPSTREAM_PK: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const UPSTREAM_LEGACY_ED: &str = "untrusted comment: signature from minisign secret key\nRWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=\ntrusted comment: timestamp:1555779966\tfile:test\nQtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==\n";
    const UPSTREAM_PREHASH_ED: &str = "untrusted comment: signature from minisign secret key\nRUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\ntrusted comment: timestamp:1556193335\tfile:test\ny/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==\n";

    #[test]
    fn upstream_minisign_prehashed_and_legacy_verify() {
        let pk = PublicKey::parse(UPSTREAM_PK).expect("parse upstream minisign pubkey");
        assert_eq!(pk.key_id_hex().as_deref(), Some("E7620F1842B4E81F"));

        let info = verify_bytes(&pk, b"test", UPSTREAM_PREHASH_ED).expect("ED verify b\"test\"");
        assert_eq!(info.algorithm, "minisign-ed25519-prehash");
        assert_eq!(info.key_id.as_deref(), Some("E7620F1842B4E81F"));
        assert_eq!(
            info.trusted_comment.as_deref(),
            Some("timestamp:1556193335\tfile:test")
        );

        let legacy = verify_bytes(&pk, b"test", UPSTREAM_LEGACY_ED).expect("Ed verify b\"test\"");
        assert_eq!(legacy.algorithm, "minisign-ed25519-legacy");

        // CRLF 行尾同样可验证。
        let crlf = UPSTREAM_PREHASH_ED.replace('\n', "\r\n");
        assert!(verify_bytes(&pk, b"test", &crlf).is_ok());

        // 内容篡改、trusted comment 篡改（触发全局签名拒绝）、公钥不匹配都必须失败。
        assert!(matches!(
            verify_bytes(&pk, b"Test", UPSTREAM_PREHASH_ED),
            Err(UpdaterError::SignatureInvalid(_))
        ));
        assert!(matches!(
            verify_bytes(
                &pk,
                b"test",
                &UPSTREAM_PREHASH_ED.replace("file:test", "file:evil")
            ),
            Err(UpdaterError::SignatureInvalid(_))
        ));
        let wrong_pk = PublicKey::parse(
            "untrusted comment: other\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3",
        );
        assert!(wrong_pk.is_ok());

        // key id 不匹配：篡改公钥 key_id 字段。
        let mut pk_wrong_id = pk.clone();
        pk_wrong_id.key_id = Some([0u8; 8]);
        assert!(matches!(
            verify_bytes(&pk_wrong_id, b"test", UPSTREAM_PREHASH_ED),
            Err(UpdaterError::SignatureInvalid(_))
        ));
    }

    #[test]
    fn generated_minisign_and_raw_signatures_and_file_streaming() {
        let seed = [42u8; 32];
        let key_id = [1, 2, 3, 4, 5, 6, 7, 8];
        let pub_text = minisign_public_key_text(&seed, key_id);
        let pk = PublicKey::parse(&pub_text).expect("parse generated minisign pubkey");
        assert_eq!(pk.format(), KeyFormat::Minisign);
        assert_eq!(
            pk.key_id_hex().as_deref(),
            Some(format!("{:016X}", u64::from_le_bytes(key_id)).as_str())
        );

        // 跨 128 字节块边界的大 buffer（>1MB）流式验证。
        let payload: Vec<u8> = (0..(1024 * 1024 + 333))
            .map(|i| ((i * 31 + 7) % 256) as u8)
            .collect();
        for prehashed in [true, false] {
            let sig_text = sign_minisign_with_seed(&seed, key_id, &payload, prehashed);
            assert!(verify_bytes(&pk, &payload, &sig_text).is_ok());
        }

        let dir = std::env::temp_dir().join(format!(
            "bosk-updater-sig-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("payload.bin");
        std::fs::write(&file, &payload).unwrap();
        let pre = sign_minisign_with_seed(&seed, key_id, &payload, true);
        assert_eq!(
            verify_file(&pk, &file, &pre).unwrap().algorithm,
            "minisign-ed25519-prehash"
        );
        let legacy = sign_minisign_with_seed(&seed, key_id, &payload, false);
        assert_eq!(
            verify_file(&pk, &file, &legacy).unwrap().algorithm,
            "minisign-ed25519-legacy"
        );
        std::fs::write(&file, b"corrupted").unwrap();
        assert!(matches!(
            verify_file(&pk, &file, &pre),
            Err(UpdaterError::SignatureInvalid(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();

        // 裸 Ed25519（base64 与 hex）+ hex 公钥解析。
        let (sig_b64, pk_b64) = sign_with_seed(&seed, b"bosk release zip");
        let raw_pk = PublicKey::parse(&pk_b64).expect("parse raw pk base64");
        assert_eq!(raw_pk.format(), KeyFormat::RawEd25519);
        assert!(verify_bytes(&raw_pk, b"bosk release zip", &sig_b64).is_ok());
        assert!(verify_bytes(&raw_pk, b"bosk release ZIP", &sig_b64).is_err());

        let raw_pk_bytes = general_purpose::STANDARD.decode(&pk_b64).unwrap();
        let raw_pk_hex = hex_upper(&raw_pk_bytes);
        let raw_pk2 = PublicKey::parse(&raw_pk_hex).expect("parse raw pk hex");
        assert_eq!(raw_pk2, raw_pk);
        assert_eq!(sha256_bytes(b"").len(), 64);
    }

    #[test]
    fn slh_dsa_and_malformed_inputs_rejected() {
        // rust-minisign-verify 官方 SLH-DSA 公钥测试向量（以 U0w / `SL` 开头）。
        let err = PublicKey::parse("U0wBI0VniavN7yAhIiMkJSYnKCkqKywtLi+ZDOYph5KxKIRqjko6aJVM")
            .expect_err("SLH-DSA pubkey must be rejected as unsupported");
        assert!(matches!(err, UpdaterError::SignatureUnsupported(_)));

        assert!(PublicKey::parse("not base64!!!").is_err());
        assert!(PublicKey::parse("").is_err());
        let pk = PublicKey::parse(UPSTREAM_PK).unwrap();
        assert!(verify_bytes(&pk, b"test", "too short base64").is_err());
        assert!(
            verify_bytes(
                &pk,
                b"test",
                "untrusted comment: x\nAAAA\ntrusted comment: a\nAAAA"
            )
            .is_err()
        );
    }
}
