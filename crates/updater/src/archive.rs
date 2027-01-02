//! 更新包解包（ZIP / `.tar.gz` / 原始单文件二进制）与路径安全（Zip Slip / 链接防护）。
//!
//! 不引入新的 zip/tar crate：ZIP 读取中央目录（支持 Stored=0 与 Deflate=8 两种标准
//! 方法，复用已有 `flate2` 纯 Rust 后端解压），TAR 解析 ustar 头（支持 GNU longname
//! 与 PAX `path=`），并校验 CRC32 / TAR 头校验和、解压总字节预算与条目数预算。
//! 任何失败都会清理解压目标目录，不残留半截文件。

use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

use flate2::read::{DeflateDecoder, GzDecoder};

use crate::error::UpdaterError;

const EOCD_SIG: u32 = 0x0605_4b50;
const CDIR_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;
const EOCD_FIXED: u64 = 22;
const MAX_EOCD_SEARCH: u64 = 22 + 65_535;
const MAX_CENTRAL_DIR_BYTES: u64 = 64 * 1024 * 1024;
/// 解压条目数硬上限（防海量空文件耗尽 inode/目录项）。
pub const DEFAULT_MAX_ENTRIES: usize = 50_000;

/// 解包摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractSummary {
    /// 写入的常规文件数量。
    pub files: usize,
    /// 写入的字节总数（不含目录）。
    pub bytes: u64,
    /// 检测到的包格式。
    pub format: ArchiveFormat,
}

/// 包格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// ZIP 压缩包。
    Zip,
    /// gzip 压缩的 tar 包（`.tar.gz` / `.tgz`）。
    TarGz,
    /// 未压缩单文件产物（如裸可执行文件或 Linux AppImage）。
    RawBinary,
}

#[derive(Debug, Clone)]
struct ZipEntry {
    name: String,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_offset: u64,
    unix_mode: u32,
}

fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

struct Crc32 {
    table: [u32; 256],
    state: u32,
}

impl Crc32 {
    fn new() -> Self {
        Self {
            table: crc32_table(),
            state: 0xFFFF_FFFF,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let idx = ((self.state ^ u32::from(b)) & 0xff) as usize;
            self.state = self.table[idx] ^ (self.state >> 8);
        }
    }

    fn finish(&self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// 检查并拼接压缩包内相对路径到 `dest_root` 下（拒绝绝对路径、盘符、`..`、NTFS ADS `:` 与 NUL）。
fn safe_join(dest_root: &Path, raw_name: &str) -> Result<PathBuf, UpdaterError> {
    if raw_name.contains('\0') {
        return Err(UpdaterError::UnsafeArchivePath(
            "路径包含 NUL 字节".to_string(),
        ));
    }
    let normalized_sep = raw_name.replace('\\', "/");
    if normalized_sep.starts_with('/') {
        return Err(UpdaterError::UnsafeArchivePath(format!(
            "拒绝绝对路径条目：{raw_name}"
        )));
    }
    let mut out = dest_root.to_path_buf();
    let mut depth = 0usize;
    for seg in normalized_sep.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(UpdaterError::UnsafeArchivePath(format!(
                "拒绝目录穿越 `..` 条目：{raw_name}"
            )));
        }
        if seg.contains(':') {
            return Err(UpdaterError::UnsafeArchivePath(format!(
                "路径段含冒号（拒绝盘符/NTFS ADS）：{raw_name}"
            )));
        }
        out.push(seg);
        depth += 1;
    }
    if depth == 0 {
        return Ok(out);
    }
    if !out.starts_with(dest_root) {
        return Err(UpdaterError::UnsafeArchivePath(format!(
            "路径越界：{raw_name}"
        )));
    }
    Ok(out)
}

fn check_symlink_parents(
    dest_root: &Path,
    target: &Path,
    symlinks: &HashSet<PathBuf>,
) -> Result<(), UpdaterError> {
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if !dir.starts_with(dest_root) || dir == dest_root {
            break;
        }
        if symlinks.contains(dir) {
            return Err(UpdaterError::UnsafeArchivePath(format!(
                "拒绝写入符号链接目录内部：{}",
                target.display()
            )));
        }
        cur = dir.parent();
    }
    Ok(())
}

fn validate_symlink_target(dest_root: &Path, link_path: &Path, link_target: &Path) -> bool {
    if link_target.is_absolute() || link_target.as_os_str().is_empty() {
        return false;
    }
    // 词法解析 `link_path.parent().join(link_target)`，确保落在 dest_root 内。
    let Some(parent) = link_path.parent() else {
        return false;
    };
    let mut stack: Vec<&std::ffi::OsStr> = Vec::new();
    let base_rel = match parent.strip_prefix(dest_root) {
        Ok(rel) => rel,
        Err(_) => return false,
    };
    for comp in base_rel.components() {
        if let Component::Normal(s) = comp {
            stack.push(s);
        }
    }
    for comp in link_target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => stack.push(s),
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

fn set_unix_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let effective = (mode & 0o777) | 0o400;
        fs::set_permissions(path, fs::Permissions::from_mode(effective))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// 按 magic bytes 检测包格式（对 `.part` 临时文件同样有效，不依赖扩展名）。
pub fn detect_format(path: &Path) -> Result<ArchiveFormat, UpdaterError> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 4];
    let n = file.read(&mut head)?;
    if n >= 4 && (&head[..2] == b"PK") && (head[2] == 0x03 || head[2] == 0x05 || head[2] == 0x07) {
        return Ok(ArchiveFormat::Zip);
    }
    if n >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Ok(ArchiveFormat::TarGz);
    }
    Ok(ArchiveFormat::RawBinary)
}

/// 解包产物到 `dest_dir`（失败时自动清空 `dest_dir`，不留下未校验的不完整内容）。
///
/// `RawBinary` 格式复制为 `dest_dir/<原文件名去 .part>`（若原名以 `.part` 结尾）。
pub fn extract_artifact(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<ExtractSummary, UpdaterError> {
    if dest_dir.exists() {
        fs::remove_dir_all(dest_dir).map_err(UpdaterError::Io)?;
    }
    fs::create_dir_all(dest_dir)?;
    let run = (|| {
        let format = detect_format(archive_path)?;
        match format {
            ArchiveFormat::Zip => {
                extract_zip(archive_path, dest_dir, max_extracted_bytes, max_entries)
            }
            ArchiveFormat::TarGz => {
                extract_tar_gz(archive_path, dest_dir, max_extracted_bytes, max_entries)
            }
            ArchiveFormat::RawBinary => {
                let name = archive_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("bosk-update.bin")
                    .strip_suffix(".part")
                    .unwrap_or_else(|| {
                        archive_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("bosk-update.bin")
                    });
                let safe = safe_join(dest_dir, name)?;
                if safe == dest_dir {
                    return Err(UpdaterError::Archive("原始文件目标名非法".to_string()));
                }
                let n = fs::copy(archive_path, &safe)?;
                if n > max_extracted_bytes {
                    return Err(UpdaterError::Archive(format!(
                        "二进制产物解压/复制后超过大小预算 {max_extracted_bytes}"
                    )));
                }
                #[cfg(unix)]
                set_unix_mode(&safe, 0o755)?;
                Ok(ExtractSummary {
                    files: 1,
                    bytes: n,
                    format,
                })
            }
        }
    })();
    if run.is_err() {
        let _ = fs::remove_dir_all(dest_dir);
        let _ = fs::create_dir_all(dest_dir);
    }
    run
}

fn parse_zip_entries(file: &mut File, file_len: u64) -> Result<Vec<ZipEntry>, UpdaterError> {
    if file_len < EOCD_FIXED {
        return Err(UpdaterError::Archive("文件太小，不是有效 ZIP".to_string()));
    }
    let search_len = (file_len).min(MAX_EOCD_SEARCH);
    let tail_offset = file_len - search_len;
    file.seek(SeekFrom::Start(tail_offset))?;
    let mut tail = vec![0u8; search_len as usize];
    file.read_exact(&mut tail)?;

    // 从后往前找 EOCD，并校验 comment 长度刚好到文件末尾（排除假签名）。
    let mut eocd_pos = None;
    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if le32(&tail[i..i + 4]) == EOCD_SIG {
            let comment_len = le16(&tail[i + 20..i + 22]) as usize;
            if i + 22 + comment_len == tail.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let pos = eocd_pos.ok_or_else(|| UpdaterError::Archive("找不到 ZIP EOCD 记录".to_string()))?;
    let disk_no = le16(&tail[pos + 4..pos + 6]);
    let cd_disk = le16(&tail[pos + 6..pos + 8]);
    if disk_no != 0 || cd_disk != 0 {
        return Err(UpdaterError::Archive("不支持多卷 ZIP 分卷包".to_string()));
    }
    let count_disk = le16(&tail[pos + 8..pos + 10]);
    let count_total = le16(&tail[pos + 10..pos + 12]);
    if count_disk != count_total {
        return Err(UpdaterError::Archive("ZIP 分卷条目计数不一致".to_string()));
    }
    let cd_size = u64::from(le32(&tail[pos + 12..pos + 16]));
    let cd_offset = u64::from(le32(&tail[pos + 16..pos + 20]));
    if cd_size == u32::MAX as u64 || count_total == u16::MAX || cd_offset == u32::MAX as u64 {
        return Err(UpdaterError::Archive(
            "ZIP64 EOCD 清单不受支持（单包超过 4GB 或 65535 条目）".to_string(),
        ));
    }
    if cd_size > MAX_CENTRAL_DIR_BYTES || cd_offset + cd_size > file_len {
        return Err(UpdaterError::Archive(
            "ZIP 中央目录偏移/大小越界".to_string(),
        ));
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;
    let mut entries = Vec::with_capacity(count_total as usize);
    let mut cursor = 0usize;
    for _ in 0..count_total {
        if cursor + 46 > cd.len() || le32(&cd[cursor..cursor + 4]) != CDIR_SIG {
            return Err(UpdaterError::Archive("ZIP 中央目录项签名损坏".to_string()));
        }
        let method = le16(&cd[cursor + 10..cursor + 12]);
        let crc32 = le32(&cd[cursor + 16..cursor + 20]);
        let mut comp_size = u64::from(le32(&cd[cursor + 20..cursor + 24]));
        let mut uncomp_size = u64::from(le32(&cd[cursor + 24..cursor + 28]));
        let name_len = usize::from(le16(&cd[cursor + 28..cursor + 30]));
        let extra_len = usize::from(le16(&cd[cursor + 30..cursor + 32]));
        let comment_len = usize::from(le16(&cd[cursor + 32..cursor + 34]));
        let external_attrs = le32(&cd[cursor + 38..cursor + 42]);
        let mut local_offset = u64::from(le32(&cd[cursor + 42..cursor + 46]));
        let end = cursor
            .checked_add(46 + name_len + extra_len + comment_len)
            .ok_or_else(|| UpdaterError::Archive("ZIP 条目长度溢出".to_string()))?;
        if end > cd.len() {
            return Err(UpdaterError::Archive("ZIP 中央目录项截断".to_string()));
        }
        let name_bytes = &cd[cursor + 46..cursor + 46 + name_len];
        let name = String::from_utf8(name_bytes.to_vec())
            .map_err(|_| UpdaterError::Archive("ZIP 文件名不是合法 UTF-8".to_string()))?;

        // ZIP64 extra field (0x0001)：按需补齐 0xffffffff 的 size / offset。
        let extra = &cd[cursor + 46 + name_len..cursor + 46 + name_len + extra_len];
        let mut ep = 0usize;
        while ep + 4 <= extra.len() {
            let tag = le16(&extra[ep..ep + 2]);
            let sz = usize::from(le16(&extra[ep + 2..ep + 4]));
            ep += 4;
            if ep + sz > extra.len() {
                break;
            }
            if tag == 0x0001 {
                let field = &extra[ep..ep + sz];
                let mut fp = 0usize;
                if uncomp_size == u64::from(u32::MAX) && fp + 8 <= field.len() {
                    uncomp_size = le64(&field[fp..fp + 8]);
                    fp += 8;
                }
                if comp_size == u64::from(u32::MAX) && fp + 8 <= field.len() {
                    comp_size = le64(&field[fp..fp + 8]);
                    fp += 8;
                }
                if local_offset == u64::from(u32::MAX) && fp + 8 <= field.len() {
                    local_offset = le64(&field[fp..fp + 8]);
                }
            }
            ep += sz;
        }

        let unix_mode = external_attrs >> 16;
        entries.push(ZipEntry {
            name,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            local_offset,
            unix_mode,
        });
        cursor = end;
    }
    Ok(entries)
}

fn local_data_offset(
    file: &mut File,
    local_offset: u64,
    file_len: u64,
) -> Result<u64, UpdaterError> {
    if local_offset + 30 > file_len {
        return Err(UpdaterError::Archive(
            "ZIP local header 偏移越界".to_string(),
        ));
    }
    file.seek(SeekFrom::Start(local_offset))?;
    let mut hdr = [0u8; 30];
    file.read_exact(&mut hdr)?;
    if le32(&hdr[0..4]) != LFH_SIG {
        return Err(UpdaterError::Archive(
            "ZIP local file header 签名不匹配".to_string(),
        ));
    }
    let name_len = u64::from(le16(&hdr[26..28]));
    let extra_len = u64::from(le16(&hdr[28..30]));
    let data_offset = local_offset + 30 + name_len + extra_len;
    if data_offset > file_len {
        return Err(UpdaterError::Archive("ZIP 数据区偏移越界".to_string()));
    }
    Ok(data_offset)
}

fn extract_zip(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<ExtractSummary, UpdaterError> {
    let mut file = File::open(archive_path)?;
    let file_len = file.metadata()?.len();
    let entries = parse_zip_entries(&mut file, file_len)?;
    if entries.len() > max_entries {
        return Err(UpdaterError::Archive(format!(
            "ZIP 条目数 {} 超过上限 {max_entries}",
            entries.len()
        )));
    }

    let mut files = 0usize;
    let mut written_total: u64 = 0;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut symlinks = HashSet::new();
    let mut deferred_link_copies: Vec<(PathBuf, PathBuf)> = Vec::new();

    for entry in &entries {
        let dest = safe_join(dest_dir, &entry.name)?;
        check_symlink_parents(dest_dir, &dest, &symlinks)?;
        let is_dir = entry.name.ends_with('/') || entry.name.ends_with('\\');
        let mode_type = entry.unix_mode & 0o170000;
        let is_symlink = mode_type == 0o120000;

        if is_symlink {
            let data_offset = local_data_offset(&mut file, entry.local_offset, file_len)?;
            if entry.compressed_size > 4096 {
                return Err(UpdaterError::UnsafeArchivePath(
                    "符号链接目标长度异常".to_string(),
                ));
            }
            let mut reader = file_for_range(archive_path, data_offset, entry.compressed_size)?;
            let target_bytes = read_zip_entry_bytes(&mut reader, entry)?;
            let target_str = String::from_utf8(target_bytes)
                .map_err(|_| UpdaterError::UnsafeArchivePath("符号链接目标非 UTF-8".to_string()))?;
            let target_path = PathBuf::from(target_str.replace('\\', "/"));
            if !validate_symlink_target(dest_dir, &dest, &target_path) {
                return Err(UpdaterError::UnsafeArchivePath(format!(
                    "符号链接目标越出解包目录：{} -> {target_str}",
                    entry.name
                )));
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            #[cfg(unix)]
            {
                create_symlink(&target_path, &dest)?;
                symlinks.insert(dest);
            }
            #[cfg(not(unix))]
            {
                let src_target = dest.parent().unwrap_or(dest_dir).join(&target_path);
                deferred_link_copies.push((src_target, dest));
            }
            continue;
        }

        if is_dir || dest == dest_dir {
            fs::create_dir_all(&dest)?;
            continue;
        }

        if written_total.saturating_add(entry.uncompressed_size) > max_extracted_bytes {
            return Err(UpdaterError::Archive(format!(
                "解压总大小超过预算 {max_extracted_bytes} 字节（zip bomb 防护）"
            )));
        }

        let data_offset = local_data_offset(&mut file, entry.local_offset, file_len)?;
        if data_offset + entry.compressed_size > file_len {
            return Err(UpdaterError::Archive(format!(
                "ZIP 条目 {} 压缩数据越界",
                entry.name
            )));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut src = file_for_range(archive_path, data_offset, entry.compressed_size)?;
        let mut out = File::create(&dest)?;
        let mut hasher = Crc32::new();
        let mut entry_written: u64 = 0;

        let copy_result = (|| -> Result<(), UpdaterError> {
            let mut buf = [0u8; 64 * 1024];
            if entry.method == 0 {
                loop {
                    let n = src.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    entry_written += n as u64;
                    if entry_written > entry.uncompressed_size {
                        return Err(UpdaterError::Archive(format!(
                            "ZIP 条目 {} Stored 实际大小超过声明值",
                            entry.name
                        )));
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                }
            } else if entry.method == 8 {
                let mut decoder = DeflateDecoder::new(src.by_ref());
                loop {
                    let n = decoder.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    entry_written += n as u64;
                    if entry_written > entry.uncompressed_size {
                        return Err(UpdaterError::Archive(format!(
                            "ZIP 条目 {} 解压大小超过声明值（疑似 zip bomb）",
                            entry.name
                        )));
                    }
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                }
            } else {
                return Err(UpdaterError::Archive(format!(
                    "ZIP 条目 {} 使用不支持的压缩方法 {}（仅支持 Stored=0 / Deflate=8）",
                    entry.name, entry.method
                )));
            }
            out.flush()?;
            Ok(())
        })();

        copy_result?;
        drop(out);
        if entry_written != entry.uncompressed_size || hasher.finish() != entry.crc32 {
            return Err(UpdaterError::Archive(format!(
                "ZIP 条目 {} CRC32 或解压大小校验失败（期望 size={} crc={:08x}，实际 size={} crc={:08x}）",
                entry.name,
                entry.uncompressed_size,
                entry.crc32,
                entry_written,
                hasher.finish()
            )));
        }
        set_unix_mode(
            &dest,
            if entry.unix_mode & 0o777 != 0 {
                entry.unix_mode
            } else {
                0o644
            },
        )?;
        written_total += entry_written;
        files += 1;
    }

    materialize_link_copies(&mut deferred_link_copies)?;

    Ok(ExtractSummary {
        files,
        bytes: written_total,
        format: ArchiveFormat::Zip,
    })
}

fn file_for_range(path: &Path, offset: u64, len: u64) -> io::Result<io::Take<File>> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    Ok(f.take(len))
}

fn read_zip_entry_bytes(
    reader: &mut io::Take<File>,
    entry: &ZipEntry,
) -> Result<Vec<u8>, UpdaterError> {
    let mut out = Vec::with_capacity(entry.uncompressed_size.min(4096) as usize);
    let mut hasher = Crc32::new();
    let mut written = 0u64;
    let read_res = if entry.method == 0 {
        reader.read_to_end(&mut out).map(|_| ())
    } else if entry.method == 8 {
        DeflateDecoder::new(reader.by_ref())
            .take(entry.uncompressed_size + 1)
            .read_to_end(&mut out)
            .map(|_| ())
    } else {
        return Err(UpdaterError::Archive(format!(
            "不支持的 ZIP 压缩方法 {}",
            entry.method
        )));
    };
    read_res?;
    written += out.len() as u64;
    hasher.update(&out);
    if written != entry.uncompressed_size || hasher.finish() != entry.crc32 {
        return Err(UpdaterError::Archive("ZIP 条目 CRC/大小不匹配".to_string()));
    }
    Ok(out)
}

fn parse_octal(field: &[u8]) -> Result<u64, UpdaterError> {
    // GNU base-256 编码：首字节最高位为 1。
    if !field.is_empty() && field[0] & 0x80 != 0 {
        let mut val: u64 = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or_else(|| UpdaterError::Archive("TAR base-256 数值溢出".to_string()))?;
        }
        return Ok(val);
    }
    let text = String::from_utf8_lossy(field);
    let trimmed = text.trim_matches(|c| c == '\0' || c == ' ');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8)
        .map_err(|_| UpdaterError::Archive(format!("TAR 八进制字段非法：{trimmed}")))
}

fn tar_string(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn verify_tar_checksum(header: &[u8]) -> bool {
    if header.len() != 512 {
        return false;
    }
    let expected = match parse_octal(&header[148..156]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut sum: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        if (148..156).contains(&i) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(b);
        }
    }
    sum == expected
}

fn pax_path(record_data: &[u8]) -> Option<String> {
    // PAX 记录格式：`<len> <key>=<value>\n`（可多条）。逐条精确按字节长度切分。
    let mut pos = 0usize;
    let mut found = None;
    while pos < record_data.len() {
        let space = record_data[pos..].iter().position(|&b| b == b' ')? + pos;
        let len_str = std::str::from_utf8(&record_data[pos..space]).ok()?;
        let record_len: usize = len_str.parse().ok()?;
        if record_len == 0 || pos + record_len > record_data.len() {
            return None;
        }
        let kv = &record_data[space + 1..pos + record_len];
        let kv_str = String::from_utf8_lossy(kv);
        if let Some(path_val) = kv_str.strip_prefix("path=") {
            let val = path_val.strip_suffix('\n').unwrap_or(path_val);
            found = Some(val.to_string());
        }
        pos += record_len;
    }
    found
}

fn extract_tar_gz(
    archive_path: &Path,
    dest_dir: &Path,
    max_extracted_bytes: u64,
    max_entries: usize,
) -> Result<ExtractSummary, UpdaterError> {
    let file = File::open(archive_path)?;
    let mut gz = GzDecoder::new(io::BufReader::new(file));
    let mut header = [0u8; 512];
    let mut files = 0usize;
    let mut entries_seen = 0usize;
    let mut written_total: u64 = 0;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut symlinks = HashSet::new();
    let mut long_name: Option<String> = None;
    let mut deferred_hardlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut deferred_link_copies: Vec<(PathBuf, PathBuf)> = Vec::new();

    loop {
        let mut read_so_far = 0usize;
        while read_so_far < 512 {
            let n = gz.read(&mut header[read_so_far..])?;
            if n == 0 {
                break;
            }
            read_so_far += n;
        }
        if read_so_far == 0 {
            break;
        }
        if read_so_far != 512 {
            return Err(UpdaterError::Archive("TAR 尾部块不足 512 字节".to_string()));
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        if !verify_tar_checksum(&header) {
            return Err(UpdaterError::Archive(
                "TAR 头 checksum 校验失败（包损坏）".to_string(),
            ));
        }

        entries_seen += 1;
        if entries_seen > max_entries + 1024 {
            return Err(UpdaterError::Archive(format!(
                "TAR 条目数超过上限 {max_entries}"
            )));
        }

        let typeflag = header[156];
        let size = parse_octal(&header[124..136])?;
        let mode = parse_octal(&header[100..108])? as u32;
        let prefix = tar_string(&header[345..500]);
        let name_raw = tar_string(&header[0..100]);
        let name = if prefix.is_empty() {
            name_raw
        } else {
            format!("{prefix}/{name_raw}")
        };

        // 读取 size 数据（512 字节对齐）+ padding。
        let padded = size
            .checked_add(511)
            .map(|v| v / 512 * 512)
            .ok_or_else(|| UpdaterError::Archive("TAR 条目大小溢出".to_string()))?;

        match typeflag {
            b'L' => {
                // GNU longname：下一 header 的文件名。
                if size > 1024 * 1024 {
                    return Err(UpdaterError::Archive("TAR longname 超长".to_string()));
                }
                let mut data = vec![0u8; size as usize];
                gz.read_exact(&mut data)?;
                long_name = Some(tar_string(&data));
                skip_exact(&mut gz, padded - size)?;
            }
            b'x' => {
                if size > 1024 * 1024 {
                    return Err(UpdaterError::Archive("TAR PAX header 超长".to_string()));
                }
                let mut data = vec![0u8; size as usize];
                gz.read_exact(&mut data)?;
                if let Some(p) = pax_path(&data) {
                    long_name = Some(p);
                }
                skip_exact(&mut gz, padded - size)?;
            }
            b'g' => {
                // 全局 PAX header（不含 path 时直接跳过）。
                skip_exact(&mut gz, padded)?;
            }
            b'0' | b'\0' | b'7' | b'5' | b'2' | b'1' => {
                let entry_name = long_name.take().unwrap_or(name);
                let dest = safe_join(dest_dir, &entry_name)?;
                check_symlink_parents(dest_dir, &dest, &symlinks)?;

                match typeflag {
                    b'5' => {
                        skip_exact(&mut gz, padded)?;
                        if dest != dest_dir {
                            fs::create_dir_all(&dest)?;
                        }
                    }
                    b'2' => {
                        if size != 0 {
                            return Err(UpdaterError::UnsafeArchivePath(
                                "TAR 符号链接条目不应有数据体".to_string(),
                            ));
                        }
                        let link_target_raw = tar_string(&header[157..257]);
                        let link_target = PathBuf::from(link_target_raw.replace('\\', "/"));
                        if !validate_symlink_target(dest_dir, &dest, &link_target) {
                            return Err(UpdaterError::UnsafeArchivePath(format!(
                                "TAR 符号链接目标越界：{entry_name} -> {link_target_raw}"
                            )));
                        }
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        #[cfg(unix)]
                        {
                            create_symlink(&link_target, &dest)?;
                            symlinks.insert(dest);
                        }
                        #[cfg(not(unix))]
                        {
                            let src_target = dest.parent().unwrap_or(dest_dir).join(&link_target);
                            deferred_link_copies.push((src_target, dest));
                        }
                    }
                    b'1' => {
                        if size != 0 {
                            return Err(UpdaterError::Archive("硬链接条目带数据体".to_string()));
                        }
                        let link_target_raw = tar_string(&header[157..257]);
                        let link_path = safe_join(dest_dir, &link_target_raw)?;
                        check_symlink_parents(dest_dir, &link_path, &symlinks)?;
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        deferred_hardlinks.push((link_path, dest));
                    }
                    _ => {
                        if written_total.saturating_add(size) > max_extracted_bytes {
                            return Err(UpdaterError::Archive(format!(
                                "TAR 解压总大小超过预算 {max_extracted_bytes} 字节"
                            )));
                        }
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let mut out = File::create(&dest)?;
                        let mut remaining = size;
                        let mut buf = [0u8; 64 * 1024];
                        while remaining > 0 {
                            let take = (remaining as usize).min(buf.len());
                            gz.read_exact(&mut buf[..take])?;
                            out.write_all(&buf[..take])?;
                            remaining -= take as u64;
                        }
                        skip_exact(&mut gz, padded - size)?;
                        out.flush()?;
                        drop(out);
                        set_unix_mode(&dest, mode)?;
                        written_total += size;
                        files += 1;
                    }
                }
            }
            _ => {
                // 其他罕见扩展头直接跳过数据区，不静默写文件。
                skip_exact(&mut gz, padded)?;
            }
        }
    }

    for (src, dst) in deferred_hardlinks {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst).map_err(|e| {
            UpdaterError::Archive(format!("TAR 硬链接目标 {} 无法解析：{e}", src.display()))
        })?;
    }
    materialize_link_copies(&mut deferred_link_copies)?;

    Ok(ExtractSummary {
        files,
        bytes: written_total,
        format: ArchiveFormat::TarGz,
    })
}

/// 在不创建原生符号链接的平台，把包内相对链接物化为目标文件副本（仅文件链接）。
fn materialize_link_copies(copies: &mut [(PathBuf, PathBuf)]) -> Result<(), UpdaterError> {
    let _ = &copies;
    #[cfg(not(unix))]
    for (src, dst) in copies.iter() {
        if src.is_file() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src, dst)?;
        }
    }
    Ok(())
}

fn skip_exact<R: Read>(reader: &mut R, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    while n > 0 {
        let take = (n as usize).min(buf.len());
        let read = reader.read(&mut buf[..take])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "TAR 数据区提前结束",
            ));
        }
        n -= read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32_of(data: &[u8]) -> u32 {
        let mut c = Crc32::new();
        c.update(data);
        c.finish()
    }

    #[test]
    fn crc32_standard_vector() {
        assert_eq!(crc32_of(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_of(b""), 0);
    }

    #[test]
    fn safe_join_blocks_traversal_and_ads() {
        let base = Path::new("C:\\staging\\extract");
        assert!(safe_join(base, "../evil").is_err());
        assert!(safe_join(base, "a/../../evil").is_err());
        assert!(safe_join(base, "/abs/evil").is_err());
        assert!(safe_join(base, "C:/evil").is_err());
        assert!(safe_join(base, "file.txt:stream").is_err());
        assert!(safe_join(base, "C:\\evil").is_err());
        let ok = safe_join(base, "bosk-0.2.0/ui-workbench.exe").unwrap();
        assert!(ok.starts_with(base));
    }

    #[test]
    fn extract_real_zip_and_tar_gz_and_raw() {
        let dir = std::env::temp_dir().join(format!(
            "bosk-updater-archive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        // 用 Python 标准库 zipfile / tarfile 生成完全标准的压缩包来测我们的解析器。
        let py_script = format!(
            r##"
import zipfile, tarfile, io, os, sys
base = r"{base}"
with zipfile.ZipFile(os.path.join(base, "a.zip"), "w", compression=zipfile.ZIP_DEFLATED) as z:
    z.writestr("bosk-0.2.0/app.bin", b"hello zip deflate" * 100)
    z.writestr("bosk-0.2.0/docs/readme.txt", b"readme")
    info = zipfile.ZipInfo("bosk-0.2.0/run.sh")
    info.external_attr = (0o755 << 16)
    z.writestr(info, b"#!/bin/sh\necho hi\n")
with zipfile.ZipFile(os.path.join(base, "evil.zip"), "w") as z:
    z.writestr("../evil.txt", b"escape")
with tarfile.open(os.path.join(base, "a.tar.gz"), "w:gz") as t:
    data = b"tar payload" * 50
    ti = tarfile.TarInfo("bosk-0.2.0-linux-x86_64/ui-workbench")
    ti.size = len(data)
    ti.mode = 0o755
    t.addfile(ti, io.BytesIO(data))
    ln = tarfile.TarInfo("bosk-0.2.0-linux-x86_64/bosk")
    ln.type = tarfile.SYMTYPE
    ln.linkname = "ui-workbench"
    t.addfile(ln)
"##,
            base = dir.display()
        );
        let status = std::process::Command::new("python")
            .args(["-c", &py_script])
            .status();
        if let Ok(st) = status
            && st.success()
        {
            let out_zip = dir.join("out-zip");
            let summary =
                extract_artifact(&dir.join("a.zip"), &out_zip, 10 * 1024 * 1024, 100).unwrap();
            assert_eq!(summary.format, ArchiveFormat::Zip);
            assert_eq!(summary.files, 3);
            assert_eq!(
                fs::read(out_zip.join("bosk-0.2.0/app.bin")).unwrap(),
                b"hello zip deflate".repeat(100)
            );
            // Zip Slip 必须失败且不写出目录。
            assert!(matches!(
                extract_artifact(&dir.join("evil.zip"), &dir.join("out-evil"), 1024, 10),
                Err(UpdaterError::UnsafeArchivePath(_))
            ));
            assert!(!dir.join("evil.txt").exists());

            let out_tar = dir.join("out-tar");
            let tsum =
                extract_artifact(&dir.join("a.tar.gz"), &out_tar, 10 * 1024 * 1024, 100).unwrap();
            assert_eq!(tsum.format, ArchiveFormat::TarGz);
            assert_eq!(
                fs::read(out_tar.join("bosk-0.2.0-linux-x86_64/ui-workbench")).unwrap(),
                b"tar payload".repeat(50)
            );

            // 篡改 zip 字节触发 CRC/解压失败清理。
            let bad_zip = dir.join("bad.zip");
            let mut bytes = fs::read(dir.join("a.zip")).unwrap();
            let mid = bytes.len() / 3;
            bytes[mid] ^= 0xff;
            fs::write(&bad_zip, bytes).unwrap();
            assert!(
                extract_artifact(&bad_zip, &dir.join("out-bad"), 10 * 1024 * 1024, 100).is_err()
            );
            let out_bad = dir.join("out-bad");
            assert!(!out_bad.join("bosk-0.2.0/app.bin").exists());
        }

        // Raw binary passthrough（.part 名字）。
        let raw = dir.join("bosk.AppImage.part");
        fs::write(&raw, b"fake-appimage-bytes").unwrap();
        let out_raw = dir.join("out-raw");
        let rsum = extract_artifact(&raw, &out_raw, 1024, 10).unwrap();
        assert_eq!(rsum.format, ArchiveFormat::RawBinary);
        assert!(out_raw.join("bosk.AppImage").exists());

        fs::remove_dir_all(&dir).unwrap();
    }
}
