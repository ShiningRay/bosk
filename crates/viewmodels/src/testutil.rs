//! 仅供 crate 内单元测试使用：确定性提交行构造与临时 git 仓库夹具。

use std::path::PathBuf;
use std::process::Command;

use git_engine::{CommitRow, GitEngine, Oid};
use std::sync::Arc;

/// 用索引 `i` 构造确定性 oid（40 位小写 hex）。
pub(crate) fn oid_hex(i: usize) -> Oid {
    Oid::from_hex(&format!("{:040x}", i)).expect("deterministic hex oid")
}

/// 用索引 `i` 构造确定性提交行（oid/author/time/subject 全部由 `i` 决定）。
/// 任何快照内容都可以用「窗口首行绝对索引 + 偏移」逐位复核（撕裂检测）。
pub(crate) fn row_of(i: usize) -> CommitRow {
    CommitRow {
        oid: oid_hex(i),
        parents: Vec::new(),
        author: format!("author {i}"),
        commit_time: 1_700_000_000 + i as i64,
        subject: format!("row {i}"),
        refs: Vec::new(),
        generation: None,
    }
}

/// 临时 git 仓库（真实 `git init`；drop 时删除目录）。
pub(crate) struct TestRepo {
    pub path: PathBuf,
}

impl TestRepo {
    pub(crate) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "bosk-viewmodels-unit-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test repo dir");
        for args in [
            ["init", "-b", "main"].as_slice(),
            ["config", "user.email", "test@bosk.local"].as_slice(),
            ["config", "user.name", "Bosk Test"].as_slice(),
        ] {
            let out = Command::new("git")
                .args(args)
                .current_dir(&path)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Self { path }
    }

    /// 打开为 `Arc<dyn GitEngine>`（gix 读引擎）。
    pub(crate) fn engine(&self) -> Arc<dyn GitEngine> {
        Arc::new(git_engine::open(&self.path).expect("open test repo"))
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
