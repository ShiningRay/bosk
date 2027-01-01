#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

/// 独立临时目录；Drop 尽力清理（Windows 偶有句柄延迟，忽略错误）。
pub struct TempRoot {
    pub path: PathBuf,
}

impl TempRoot {
    pub fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let seq = NEXT_TEMP.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "bosk-identity-{tag}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        // 取规范真实路径：Windows TEMP 可能是 8.3 短名（RUNNER~1），而
        // git 的 includeIf "gitdir:..." 按长名真实路径匹配，必须统一。
        let path = canonicalize_root(&path);
        Self { path }
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.path.join(rel)
    }

    pub fn write(&self, rel: impl AsRef<Path>, content: &str) -> PathBuf {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&path, content).expect("write temp file");
        path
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

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 临时 HOME / GIT_CONFIG_GLOBAL 隔离上下文。
pub struct GitEnv {
    pub home: PathBuf,
    pub global_config: PathBuf,
}

impl GitEnv {
    pub fn new(home: impl Into<PathBuf>, global_config: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            global_config: global_config.into(),
        }
    }
}

/// 在隔离环境中运行 git（不修改进程全局环境变量，测试可并行）。
pub fn git_output(cwd: &Path, env: &GitEnv, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .env("HOME", &env.home)
        .env("GIT_CONFIG_GLOBAL", &env.global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git")
}

/// 运行 git 并断言成功，返回 stdout。
pub fn git_ok(cwd: &Path, env: &GitEnv, args: &[&str]) -> String {
    let output = git_output(cwd, env, args);
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}\n{}",
        cwd.display(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// 初始化一个真实 git 仓库（不产生提交）。
pub fn init_git_repo(path: &Path, env: &GitEnv) {
    fs::create_dir_all(path).expect("create repo dir");
    git_ok(path, env, &["init", "-q"]);
}

/// 读取 git config --show-origin 的单行输出，拆成 `(origin, value)`。
pub fn show_origin_value(cwd: &Path, env: &GitEnv, key: &str) -> (String, String) {
    let output = git_ok(cwd, env, &["config", "--show-origin", key]);
    let line = output.trim_end_matches(['\r', '\n']);
    let (origin, value) = line
        .split_once('\t')
        .unwrap_or_else(|| panic!("unexpected git config --show-origin output: {line:?}"));
    (origin.to_string(), value.to_string())
}

/// 读取 git config 值（去掉行尾换行，保留其它字符）。
pub fn config_get(cwd: &Path, env: &GitEnv, key: &str) -> String {
    let output = git_ok(cwd, env, &["config", "--get", key]);
    output.trim_end_matches(['\r', '\n']).to_string()
}

/// 把路径转成测试断言用的正斜杠文本（Windows 上 git 输出正斜杠）。
pub fn slash_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.into_owned()
    }
}
