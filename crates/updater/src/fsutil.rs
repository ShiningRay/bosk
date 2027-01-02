//! 跨平台原子写文件与目录复制辅助。

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::error::UpdaterError;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 在同目录写临时文件后原子替换目标（Windows 用 `MoveFileExW` REPLACE_EXISTING）。
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), UpdaterError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        let mut file = opts.open(&tmp)?;
        std::io::Write::write_all(&mut file, data)?;
        file.sync_all()?;
        drop(file);
        replace_file(&tmp, path)
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(UpdaterError::Io(err));
    }
    Ok(())
}

/// 原子写入格式化 JSON（UTF-8 无 BOM、末尾 LF）。
pub fn atomic_write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), UpdaterError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

/// 原子替换文件：目标已存在时覆盖。非 Windows 用 `rename`（POSIX 原子覆盖）。
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let from_wide: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let to_wide: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: 两个指针均为以 NUL 结尾的有效 UTF-16 缓冲区，调用期间存活。
        let ok = unsafe {
            MoveFileExW(
                from_wide.as_ptr(),
                to_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

/// 删除文件或目录（不存在视为成功）。
pub fn remove_path_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// 递归复制目录内容（`src` 目录本身的内容进入 `dst`）。
/// 保留 Unix 可执行权限；符号链接仅在目标为相对路径时复制链接本身。
pub fn copy_dir_contents(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            copy_symlink(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            copy_dir_contents(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    &dst_path,
                    fs::Permissions::from_mode(meta.permissions().mode()),
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let target = fs::read_link(src)?;
    if target.is_absolute()
        || target
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("拒绝复制指向目录外的符号链接：{}", src.display()),
        ));
    }
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(windows)]
fn copy_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    // Windows 更新包（便携 zip）不依赖符号链接；若遇到链接则复制解析后的目标文件。
    fs::copy(src, dst).map(|_| ())
}

/// 判断目标进程是否存在（跨平台辅助用于路径/锁文件信息描述）。
pub fn sibling_temp_path(target: &Path, tag: &str) -> Result<PathBuf, UpdaterError> {
    let parent = target.parent().ok_or_else(|| {
        UpdaterError::Preflight(format!("目标路径没有父目录：{}", target.display()))
    })?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("bosk-install");
    Ok(parent.join(format!(".{name}.bosk-{tag}-{}", std::process::id())))
}
