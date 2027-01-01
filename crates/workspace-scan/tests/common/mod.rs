#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct TempWorkspace {
    pub root: PathBuf,
    links: Vec<PathBuf>,
}

impl TempWorkspace {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "bosk-ws-scan-{tag}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        // 取规范真实路径（Windows 上 TEMP 可能是 8.3 短名 RUNNER~1，
        // git worktree 写出的 gitdir 是长名 runneradmin；统一为真实路径，
        // 避免测试夹具与 git 生成路径文本形式不一致）。
        let root = canonicalize_root(&root);
        Self {
            root,
            links: Vec::new(),
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn mkdir(&self, rel: &str) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(&path).unwrap();
        path
    }

    pub fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path
    }

    /// 构造 `.git` 目录的普通仓库夹具。
    pub fn mk_git_dir_repo(&self, rel: &str) -> PathBuf {
        let path = self.mkdir(rel);
        fs::create_dir_all(path.join(".git")).unwrap();
        path
    }

    /// 构造 bare 仓库夹具（HEAD + objects/ + refs/）。
    pub fn mk_bare_repo(&self, rel: &str) -> PathBuf {
        let path = self.mkdir(rel);
        fs::create_dir_all(path.join("objects")).unwrap();
        fs::create_dir_all(path.join("refs").join("heads")).unwrap();
        fs::write(path.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        path
    }

    pub fn link_dir(&mut self, target: &Path, link: &Path) -> io::Result<()> {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent)?;
        }
        create_dir_link(target, link)?;
        self.links.push(link.to_path_buf());
        Ok(())
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        for link in &self.links {
            remove_dir_link(link);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn canonicalize_root(path: &Path) -> PathBuf {
    let canonical = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => return path.to_path_buf(),
    };
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    canonical
}

fn create_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => Ok(()),
            Err(symlink_err) => {
                // mklink 是 cmd 内建命令，且 Rust 对 cmd 的逐参数转义会破坏
                // 路径里的反斜杠（Invalid switch - "\back"），这里整条命令行
                // 以 raw_arg 原样传入。
                let cmdline = format!("mklink /J \"{}\" \"{}\"", link.display(), target.display());
                let output = std::process::Command::new("cmd")
                    .arg("/C")
                    .raw_arg(cmdline)
                    .output()?;
                if output.status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "symlink_dir failed ({symlink_err}); mklink /J failed ({})",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )))
                }
            }
        }
    }
}

fn remove_dir_link(link: &Path) {
    #[cfg(windows)]
    {
        let _ = fs::remove_dir(link);
    }
    #[cfg(unix)]
    {
        let _ = fs::remove_file(link);
    }
}

pub fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}
