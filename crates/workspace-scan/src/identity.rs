//! 目录访问身份与环防护：
//! Unix 用 `(dev, ino)` 集合；Windows 用规范真实路径集合（对符号链接/junction
//! 调 `canonicalize` 解析目标，普通目录由父真实路径拼接）。

use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::fs::Metadata;
    use std::os::unix::fs::MetadataExt;

    pub struct Visited(HashSet<(u64, u64)>);

    pub struct RootToken;

    pub struct ChildToken;

    impl Visited {
        pub fn new(root: &Path) -> io::Result<(Self, RootToken)> {
            let meta = std::fs::metadata(root)?;
            let mut ids = HashSet::new();
            ids.insert((meta.dev(), meta.ino()));
            Ok((Self(ids), RootToken))
        }

        pub fn try_claim_child(
            &mut self,
            _child_path: &Path,
            _parent_real: &Path,
            _name: &OsStr,
            followed_meta: Option<&Metadata>,
            _is_link: bool,
        ) -> io::Result<Option<ChildToken>> {
            let followed_meta =
                followed_meta.ok_or_else(|| io::Error::other("missing directory metadata"))?;
            let id = (followed_meta.dev(), followed_meta.ino());
            Ok(self.0.insert(id).then_some(ChildToken))
        }
    }

    impl RootToken {
        pub fn job_real_path(&self) -> &Path {
            // Unix 路径下不使用该值，仅为统一 Job 构造签名保留占位。
            Path::new("")
        }
    }

    impl ChildToken {
        pub fn real_path(&self) -> PathBuf {
            PathBuf::new()
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::fs::Metadata;

    use crate::path_util::{path_key, strip_verbatim_prefix};

    pub struct Visited(HashSet<String>);

    pub struct RootToken {
        real_path: PathBuf,
    }

    pub struct ChildToken {
        real_path: PathBuf,
    }

    impl Visited {
        pub fn new(root: &Path) -> io::Result<(Self, RootToken)> {
            let canonical = std::fs::canonicalize(root)?;
            let real_path = strip_verbatim_prefix(&canonical);
            let mut seen = HashSet::new();
            seen.insert(path_key(&real_path));
            Ok((Self(seen), RootToken { real_path }))
        }

        pub fn try_claim_child(
            &mut self,
            child_path: &Path,
            parent_real: &Path,
            name: &OsStr,
            _followed_meta: Option<&Metadata>,
            is_link: bool,
        ) -> io::Result<Option<ChildToken>> {
            let real_path = if is_link {
                let canonical = std::fs::canonicalize(child_path)?;
                strip_verbatim_prefix(&canonical)
            } else {
                parent_real.join(name)
            };
            let key = path_key(&real_path);
            if self.0.insert(key) {
                Ok(Some(ChildToken { real_path }))
            } else {
                Ok(None)
            }
        }
    }

    impl RootToken {
        pub fn job_real_path(&self) -> &Path {
            &self.real_path
        }
    }

    impl ChildToken {
        pub fn real_path(&self) -> PathBuf {
            self.real_path.clone()
        }
    }
}

pub(crate) use imp::Visited;
