//! 500+ 边界仓库 fixture 黄金测试库（暂存语义，issue #23 / docs/plan.md §8 R4）。
//!
//! 运行：`cargo test -p diff-core`（纯 cargo，无外部服务；依赖系统 git）。
//! 本文件是自定义 harness（Cargo.toml `harness = false`），因此可以直接：
//! - `cargo test -p diff-core --test staging_golden_500 -- --list`
//! - `cargo test -p diff-core --test staging_golden_500 -- --case "<case-id>"`
//! - 环境变量 `BOSK_STAGING_GOLDEN_CASE="<case-id>"`
//! - 失败复现注入：`--force-fail "<case-id>"`（只用于验证失败落盘机制）
//!
//! 每个案例：真实 git 仓库（模板复用，逐场景 reset）+ 程序化场景构造 +
//! 真实 `git diff` 产出 patch → 被测引擎 `stage`/`unstage` → 与独立黄金模型
//! 对比 `git ls-files -s` 与 `git diff --cached`。任何失败都会把 case 信息、
//! 操作序列、仓库快照和工作区文件落盘到
//! `target/staging-golden-failures/<case-id>/`。

mod golden_support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use diff_core::patch::{FilePatch, LineKind, parse_patch};
use diff_core::stage::{
    FileSelection, HunkSelection, StageError, StageOutcome, StageRequest, StageSelection, stage,
    unstage,
};
use golden_support::{
    Baseline, ExpectedEntry, ExpectedIndex, FailureMeta, FileSpec, Repo, dump_fixture,
};

// ---------------------------------------------------------------------------
// Scenario model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Doc {
    lines: Vec<String>,
    eols: Vec<&'static str>,
}

impl Doc {
    fn uniform(lines: &[&str], eol: &'static str, trailing: bool) -> Self {
        let len = lines.len();
        let mut eols = vec![eol; len];
        if !trailing && let Some(last) = eols.last_mut() {
            *last = "";
        }
        Self {
            lines: lines.iter().map(|s| (*s).to_string()).collect(),
            eols,
        }
    }

    fn mixed(lines: &[&str], pattern: &[&'static str]) -> Self {
        assert!(!pattern.is_empty(), "mixed EOL pattern must not be empty");
        let eols = (0..lines.len())
            .map(|i| pattern[i % pattern.len()])
            .collect();
        Self {
            lines: lines.iter().map(|s| (*s).to_string()).collect(),
            eols,
        }
    }

    fn numbered(count: usize) -> Self {
        let lines: Vec<String> = (1..=count).map(|i| format!("line {i:02}")).collect();
        let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        Self::uniform(&line_refs, "\n", true)
    }

    fn set(&mut self, index: usize, text: &str) {
        self.lines[index] = text.to_string();
    }

    fn set_eol(&mut self, index: usize, eol: &'static str) {
        self.eols[index] = eol;
    }

    fn remove(&mut self, index: usize) {
        self.lines.remove(index);
        self.eols.remove(index);
    }

    fn insert(&mut self, at: usize, text: &str, eol: &'static str) {
        self.lines.insert(at, text.to_string());
        self.eols.insert(at, eol);
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = String::new();
        for (line, eol) in self.lines.iter().zip(&self.eols) {
            out.push_str(line);
            out.push_str(eol);
        }
        out.into_bytes()
    }
}

#[derive(Clone, Debug)]
enum IndexOp {
    Set {
        path: String,
        mode: u32,
        content: Vec<u8>,
    },
    Remove {
        path: String,
    },
}

#[derive(Clone, Debug)]
enum Action {
    Modify {
        path: String,
        post: Vec<u8>,
    },
    NewText {
        path: String,
        post: Vec<u8>,
    },
    DeleteFile {
        path: String,
    },
    Rename {
        from: String,
        to: String,
        post: Option<Vec<u8>>,
        chmod_plus_x: bool,
    },
    IndexOps {
        ops: Vec<IndexOp>,
    },
    SubmoduleDirty {
        path: String,
    },
}

#[derive(Clone, Debug)]
struct Scenario {
    id: &'static str,
    category: &'static str,
    baseline: Vec<FileSpec>,
    action: Action,
}

fn modify_scenario(
    id: &'static str,
    category: &'static str,
    path: &str,
    base: Vec<u8>,
    post: Vec<u8>,
) -> Scenario {
    Scenario {
        id,
        category,
        baseline: vec![FileSpec::regular(path, base)],
        action: Action::Modify {
            path: path.to_string(),
            post,
        },
    }
}

fn scenario_list() -> Vec<Scenario> {
    let mut out = Vec::new();

    // ---------------- CRLF / mixed line endings ----------------
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06", "line 07",
                "line 08", "line 09", "line 10", "line 11", "line 12",
            ],
            "\r\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "LINE 02 CHANGED");
        post.set(10, "LINE 11 CHANGED");
        out.push(modify_scenario(
            "crlf/all-crlf/multi-hunk",
            "crlf",
            "crlf.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let lines = [
            "line 01", "line 02", "line 03", "line 04", "line 05", "line 06", "line 07", "line 08",
            "line 09", "line 10",
        ];
        let base = Doc::mixed(
            &lines,
            &[
                "\r\n", "\n", "\r\n", "\n", "\r\n", "\r\n", "\n", "\r\n", "\n", "\r\n",
            ],
        );
        let mut post = base.clone();
        post.set(1, "LINE 02 CHANGED");
        post.remove(4); // remove line 05 (CRLF)
        post.set(5, "LINE 07 CHANGED"); // original line 07
        post.insert(8, "INSERTED AFTER 09", "\r\n");
        out.push(modify_scenario(
            "crlf/mixed/replace-delete-insert",
            "crlf",
            "mixed.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06", "line 07",
                "line 08", "line 09", "line 10",
            ],
            "\r\n",
            true,
        );
        let mut post = base.clone();
        for idx in (3..7).rev() {
            post.remove(idx);
        }
        post.insert(3, "NEW BLOCK A", "\r\n");
        post.insert(4, "NEW BLOCK B", "\r\n");
        post.insert(5, "NEW BLOCK C", "\r\n");
        out.push(modify_scenario(
            "crlf/all-crlf/block-replace",
            "crlf",
            "crlf-block.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "LINE 02 CRLF");
        post.set_eol(1, "\r\n");
        post.remove(4);
        post.insert(post.lines.len(), "APPENDED CRLF", "\r\n");
        out.push(modify_scenario(
            "crlf/lf-to-crlf/mixed-change",
            "crlf",
            "line-ending-change.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- No trailing newline ----------------
    {
        let mut base = Doc::uniform(&["head", "mid", "last"], "\n", true);
        base.set_eol(2, "");
        let mut post = base.clone();
        post.set(2, "LAST");
        out.push(modify_scenario(
            "nonl/replace-last",
            "no_trailing_newline",
            "tail.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let mut base = Doc::uniform(&["head", "mid", "last"], "\n", true);
        base.set_eol(2, "");
        let mut post = base.clone();
        post.set_eol(2, "\n");
        out.push(modify_scenario(
            "nonl/add-trailing-newline",
            "no_trailing_newline",
            "add-newline.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(&["head", "mid", "last"], "\n", true);
        let mut post = base.clone();
        post.set(2, "LAST");
        post.set_eol(2, "");
        out.push(modify_scenario(
            "nonl/remove-trailing-newline",
            "no_trailing_newline",
            "remove-newline.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let mut base = Doc::uniform(&["a", "b", "last"], "\n", true);
        base.set_eol(2, "");
        let mut post = base.clone();
        post.set_eol(2, "\n");
        post.insert(post.lines.len(), "added", "");
        out.push(modify_scenario(
            "nonl/append-after-nonl",
            "no_trailing_newline",
            "append-after-nonl.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let mut base = Doc::uniform(&["a", "b", "c", "last"], "\r\n", true);
        base.set_eol(3, "");
        let mut post = base.clone();
        post.set(1, "B CHANGED");
        post.set(3, "LAST");
        out.push(modify_scenario(
            "nonl/crlf-replace-last",
            "no_trailing_newline",
            "crlf-tail.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Rename ----------------
    {
        let base = Doc::uniform(&["alpha", "beta", "gamma", "delta", "epsilon"], "\n", true);
        out.push(Scenario {
            id: "rename/only-ascii",
            category: "rename",
            baseline: vec![FileSpec::regular("old-name.txt", base.bytes())],
            action: Action::Rename {
                from: "old-name.txt".to_string(),
                to: "new-name.txt".to_string(),
                post: None,
                chmod_plus_x: false,
            },
        });
    }
    {
        let base = Doc::uniform(
            &["第一行", "第二行", "第三行", "第四行", "第五行"],
            "\r\n",
            true,
        );
        out.push(Scenario {
            id: "rename/only-unicode-crlf",
            category: "rename",
            baseline: vec![FileSpec::regular("旧名字.txt", base.bytes())],
            action: Action::Rename {
                from: "旧名字.txt".to_string(),
                to: "新目录/新名字.txt".to_string(),
                post: None,
                chmod_plus_x: false,
            },
        });
    }
    {
        let base = Doc::numbered(12);
        let mut post = base.clone();
        post.set(5, "LINE 06 CHANGED");
        out.push(Scenario {
            id: "rename/mod-single-replace",
            category: "rename",
            baseline: vec![FileSpec::regular("old-mod.txt", base.bytes())],
            action: Action::Rename {
                from: "old-mod.txt".to_string(),
                to: "new-mod.txt".to_string(),
                post: Some(post.bytes()),
                chmod_plus_x: false,
            },
        });
    }
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06", "line 07",
                "line 08", "line 09", "line 10", "line 11", "line 12",
            ],
            "\r\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "LINE 02 CHANGED");
        post.set(10, "LINE 11 CHANGED");
        out.push(Scenario {
            id: "rename/mod-multi-hunk-crlf",
            category: "rename",
            baseline: vec![FileSpec::regular("old-crlf.txt", base.bytes())],
            action: Action::Rename {
                from: "old-crlf.txt".to_string(),
                to: "new-crlf.txt".to_string(),
                post: Some(post.bytes()),
                chmod_plus_x: false,
            },
        });
    }
    {
        let mut base = Doc::uniform(&["a", "b", "c", "last"], "\n", true);
        base.set_eol(3, "");
        let mut post = base.clone();
        post.set(3, "LAST");
        out.push(Scenario {
            id: "rename/mod-nonl",
            category: "rename",
            baseline: vec![FileSpec::regular("old-nonl.txt", base.bytes())],
            action: Action::Rename {
                from: "old-nonl.txt".to_string(),
                to: "new-nonl.txt".to_string(),
                post: Some(post.bytes()),
                chmod_plus_x: false,
            },
        });
    }
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(4, "LINE 05 CHANGED");
        out.push(Scenario {
            id: "rename/mod-mode",
            category: "rename",
            baseline: vec![FileSpec::regular("old-mode.txt", base.bytes())],
            action: Action::Rename {
                from: "old-mode.txt".to_string(),
                to: "new-mode.txt".to_string(),
                post: Some(post.bytes()),
                chmod_plus_x: true,
            },
        });
    }
    {
        let base: Vec<u8> = (0..=255u8).collect();
        out.push(Scenario {
            id: "rename/only-binary",
            category: "rename",
            baseline: vec![FileSpec::regular("old-bin.dat", base)],
            action: Action::Rename {
                from: "old-bin.dat".to_string(),
                to: "new-bin.dat".to_string(),
                post: None,
                chmod_plus_x: false,
            },
        });
    }

    // ---------------- Binary rejection ----------------
    {
        let base = vec![0u8, 1, 2, 3, 0, 255, b'A', b'B', 0, 10, 13, 7];
        let post = vec![0u8, 1, 4, 3, 0, 254, b'A', b'C', 0, 10, 13, 7];
        out.push(modify_scenario(
            "binary/modify-nul",
            "binary",
            "bin/dat.bin",
            base,
            post,
        ));
    }
    {
        let base: Vec<u8> = (0..128u8).collect();
        let post: Vec<u8> = (0..128u8).map(|i| if i == 64 { 255 } else { i }).collect();
        out.push(Scenario {
            id: "binary/new-nul",
            category: "binary",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::NewText {
                path: "new.bin".to_string(),
                post,
            },
        });
        let _ = base;
    }
    {
        let base: Vec<u8> = (0..96u8).rev().collect();
        out.push(Scenario {
            id: "binary/delete-nul",
            category: "binary",
            baseline: vec![FileSpec::regular("bin/gone.bin", base)],
            action: Action::DeleteFile {
                path: "bin/gone.bin".to_string(),
            },
        });
    }
    {
        let base: Vec<u8> = (0..=255u8).rev().collect();
        let post: Vec<u8> = base.iter().map(|b| if *b == 42 { 7 } else { *b }).collect();
        out.push(Scenario {
            id: "binary/rename-modify-nul",
            category: "binary",
            baseline: vec![FileSpec::regular("old-bin.dat", base)],
            action: Action::Rename {
                from: "old-bin.dat".to_string(),
                to: "new-bin.dat".to_string(),
                post: Some(post),
                chmod_plus_x: false,
            },
        });
    }

    // ---------------- Partial line overlap ----------------
    {
        let base = Doc::uniform(
            &[
                "row 1", "row 2", "row 3", "row 4", "row 5", "row 6", "row 7",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "ROW 2");
        post.set(2, "ROW 3");
        post.set(3, "ROW 4");
        out.push(modify_scenario(
            "overlap/adjacent-3-replace",
            "partial_line_overlap",
            "overlap.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(&["a1", "a2", "a3", "a4", "a5", "a6"], "\n", true);
        let mut post = base.clone();
        post.remove(2);
        post.insert(2, "NEW A", "\n");
        post.insert(3, "NEW B", "\n");
        out.push(modify_scenario(
            "overlap/line-replaced-by-two",
            "partial_line_overlap",
            "replace-two.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "line 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7", "line 8",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        for idx in (1..=3).rev() {
            post.remove(idx);
        }
        // Original line 7 now at index 3; insert before it.
        post.insert(3, "NEW A", "\n");
        post.insert(4, "NEW B", "\n");
        out.push(modify_scenario(
            "overlap/delete3-insert2",
            "partial_line_overlap",
            "delete-insert.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "line 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7", "line 8",
                "line 9",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "LINE 2");
        post.set(3, "LINE 4");
        post.set(5, "LINE 6");
        post.set(7, "LINE 8");
        out.push(modify_scenario(
            "overlap/alternating-4",
            "partial_line_overlap",
            "alternating.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Multiple / adjacent hunks ----------------
    {
        let base = Doc::numbered(20);
        let mut post = base.clone();
        post.set(1, "LINE 02");
        post.set(9, "LINE 10");
        out.push(modify_scenario(
            "hunks/two-adjacent",
            "multi_hunk_adjacent",
            "hunks-two.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(30);
        let mut post = base.clone();
        post.set(2, "LINE 03");
        post.set(13, "LINE 14");
        post.set(24, "LINE 25");
        out.push(modify_scenario(
            "hunks/three-separated",
            "multi_hunk_adjacent",
            "hunks-three.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(24);
        let mut post = base.clone();
        post.set(2, "LINE 03 CHANGED");
        post.insert(12, "INSERT A", "\n");
        post.insert(13, "INSERT B", "\n");
        post.remove(21); // original line 20
        out.push(modify_scenario(
            "hunks/mixed-block-hunks",
            "multi_hunk_adjacent",
            "hunks-mixed.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Empty files / new files / deleted files ----------------
    {
        let post = Doc::uniform(&["first", "second", "third", "fourth", "fifth"], "\n", true);
        out.push(modify_scenario(
            "empty/from-empty-to-text",
            "empty_file",
            "empty-to-text.txt",
            Vec::new(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(&["first", "second", "third", "fourth", "fifth"], "\n", true);
        out.push(modify_scenario(
            "empty/from-text-to-empty",
            "empty_file",
            "text-to-empty.txt",
            base.bytes(),
            Vec::new(),
        ));
    }
    {
        out.push(Scenario {
            id: "empty/new-empty",
            category: "empty_file",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "new-empty.txt".to_string(),
                    mode: 0o100644,
                    content: Vec::new(),
                }],
            },
        });
    }
    {
        out.push(Scenario {
            id: "empty/delete-empty",
            category: "empty_file",
            baseline: vec![
                FileSpec::regular("anchor.txt", b"anchor\n".to_vec()),
                FileSpec::regular("gone-empty.txt", Vec::new()),
            ],
            action: Action::DeleteFile {
                path: "gone-empty.txt".to_string(),
            },
        });
    }
    {
        let post = Doc::uniform(
            &[
                "fresh one",
                "fresh two",
                "fresh three",
                "fresh four",
                "fresh five",
            ],
            "\n",
            true,
        );
        out.push(Scenario {
            id: "newfile/ascii-multi-line",
            category: "new_file",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::NewText {
                path: "fresh.txt".to_string(),
                post: post.bytes(),
            },
        });
    }
    {
        let mut doc = Doc::uniform(&["one", "two", "three", "four"], "\r\n", true);
        doc.set_eol(3, "");
        out.push(Scenario {
            id: "newfile/crlf-nonl",
            category: "new_file",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::NewText {
                path: "fresh-crlf.txt".to_string(),
                post: doc.bytes(),
            },
        });
    }
    {
        let content = Doc::uniform(
            &["#!/bin/sh", "echo one", "echo two", "echo three"],
            "\n",
            true,
        );
        out.push(Scenario {
            id: "newfile/exec",
            category: "new_file",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "new-exec.sh".to_string(),
                    mode: 0o100755,
                    content: content.bytes(),
                }],
            },
        });
    }
    {
        let base = Doc::uniform(&["one", "two", "three", "four", "five"], "\n", true);
        out.push(Scenario {
            id: "deletefile/plain",
            category: "deleted_file",
            baseline: vec![FileSpec::regular("delete-me.txt", base.bytes())],
            action: Action::DeleteFile {
                path: "delete-me.txt".to_string(),
            },
        });
    }
    {
        let mut base = Doc::uniform(&["one", "two", "three", "last"], "\r\n", true);
        base.set_eol(3, "");
        out.push(Scenario {
            id: "deletefile/crlf-nonl",
            category: "deleted_file",
            baseline: vec![FileSpec::regular("delete-crlf.txt", base.bytes())],
            action: Action::DeleteFile {
                path: "delete-crlf.txt".to_string(),
            },
        });
    }

    // ---------------- File mode changes ----------------
    {
        let base = Doc::uniform(&["#!/bin/sh", "echo one", "echo two"], "\n", true);
        let bytes = base.bytes();
        out.push(Scenario {
            id: "mode/plus-x-only",
            category: "mode_change",
            baseline: vec![FileSpec::regular("script.sh", bytes.clone())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "script.sh".to_string(),
                    mode: 0o100755,
                    content: bytes,
                }],
            },
        });
    }
    {
        let base = Doc::uniform(&["#!/bin/sh", "echo one", "echo two"], "\n", true);
        let bytes = base.bytes();
        out.push(Scenario {
            id: "mode/minus-x-only",
            category: "mode_change",
            baseline: vec![FileSpec::executable("script.sh", bytes.clone())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "script.sh".to_string(),
                    mode: 0o100644,
                    content: bytes,
                }],
            },
        });
    }
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(2, "LINE 03 CHANGED");
        post.set(3, "LINE 04 CHANGED");
        out.push(Scenario {
            id: "mode/plus-x-content",
            category: "mode_change",
            baseline: vec![FileSpec::regular("script.sh", base.bytes())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "script.sh".to_string(),
                    mode: 0o100755,
                    content: post.bytes(),
                }],
            },
        });
    }
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06", "line 07",
                "line 08", "line 09", "line 10",
            ],
            "\r\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "LINE 02 CHANGED");
        post.set(8, "LINE 09 CHANGED");
        out.push(Scenario {
            id: "mode/minus-x-crlf-content",
            category: "mode_change",
            baseline: vec![FileSpec::executable("script.sh", base.bytes())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "script.sh".to_string(),
                    mode: 0o100644,
                    content: post.bytes(),
                }],
            },
        });
    }

    // ---------------- Symlink semantics ----------------
    {
        out.push(Scenario {
            id: "symlink/modify-target",
            category: "symlink",
            baseline: vec![FileSpec::special("link", 0o120000, b"target-old".to_vec())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "link".to_string(),
                    mode: 0o120000,
                    content: b"target-new".to_vec(),
                }],
            },
        });
    }
    {
        out.push(Scenario {
            id: "symlink/new-target",
            category: "symlink",
            baseline: vec![FileSpec::regular("anchor.txt", b"anchor\n".to_vec())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "new-link".to_string(),
                    mode: 0o120000,
                    content: b"dir target with space".to_vec(),
                }],
            },
        });
    }
    {
        out.push(Scenario {
            id: "symlink/delete-target",
            category: "symlink",
            baseline: vec![FileSpec::special("link", 0o120000, b"target-old".to_vec())],
            action: Action::IndexOps {
                ops: vec![IndexOp::Remove {
                    path: "link".to_string(),
                }],
            },
        });
    }
    {
        out.push(Scenario {
            id: "symlink/rename-target",
            category: "symlink",
            baseline: vec![FileSpec::special(
                "old-link",
                0o120000,
                b"target-old".to_vec(),
            )],
            action: Action::IndexOps {
                ops: vec![
                    IndexOp::Remove {
                        path: "old-link".to_string(),
                    },
                    IndexOp::Set {
                        path: "new-link".to_string(),
                        mode: 0o120000,
                        content: b"target-old".to_vec(),
                    },
                ],
            },
        });
    }

    // ---------------- Submodule (gitlink) semantics ----------------
    {
        out.push(Scenario {
            id: "submodule/commit-update",
            category: "submodule",
            baseline: vec![FileSpec::special(
                "sub",
                0o160000,
                b"1111111111111111111111111111111111111111".to_vec(),
            )],
            action: Action::IndexOps {
                ops: vec![IndexOp::Set {
                    path: "sub".to_string(),
                    mode: 0o160000,
                    content: b"2222222222222222222222222222222222222222".to_vec(),
                }],
            },
        });
        out.push(Scenario {
            id: "submodule/dirty-worktree",
            category: "submodule",
            baseline: vec![FileSpec::special(
                "sub",
                0o160000,
                b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
            )],
            action: Action::SubmoduleDirty {
                path: "sub".to_string(),
            },
        });
    }

    // ---------------- Encoding (UTF-8 BOM / CJK / emoji / unicode paths) ----------------
    {
        let base = Doc::uniform(
            &[
                "\u{feff}// 文件头",
                "// 第二行",
                "// 第三行",
                "// 第四行",
                "// 第五行",
                "// 第六行",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(2, "// 第三行 修改");
        post.set(4, "// 第五行 emoji 🚀");
        out.push(modify_scenario(
            "encoding/utf8-bom-modify",
            "encoding",
            "bom.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &["\u{feff}// 第一行", "// 第二行", "// 第三行", "// 第四行"],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(0, "\u{feff}// 新文件头 BOM");
        out.push(modify_scenario(
            "encoding/utf8-bom-first-line",
            "encoding",
            "bom-first.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "第一行：中文",
                "第二行：日本語",
                "第三行：한국어",
                "第四行：中文",
                "第五行：日本語",
                "第六行：한국어",
                "第七行：中文",
                "第八行：日本語",
                "第九行：한국어",
                "第十行：中文",
                "第十一行：日本語",
                "第十二行：한국어",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(1, "第二行：日本語と한국어");
        post.set(10, "第十一行：emoji 👨‍👩‍👧‍👦");
        out.push(modify_scenario(
            "encoding/cjk-emoji-multi-hunk",
            "encoding",
            "cjk.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &[
                "第一行",
                "第二行",
                "第三行",
                "第四行",
                "第五行",
                "第六行",
                "第七行",
                "第八行",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(2, "第三行 修改");
        post.set(5, "第六行 修改");
        out.push(modify_scenario(
            "encoding/unicode-path-space",
            "encoding",
            "目录 with space/文件 名.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Large files with few changes ----------------
    {
        let base = Doc::numbered(4000);
        let mut post = base.clone();
        post.set(0, "LINE 0001 CHANGED");
        post.set(1999, "LINE 2000 CHANGED");
        post.set(3999, "LINE 4000 CHANGED");
        out.push(modify_scenario(
            "large/4000-lines-few-changes",
            "large_file",
            "large.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let long_old = "x".repeat(40_000);
        let long_new = "y".repeat(40_000);
        let base = Doc::uniform(
            &[
                "line 01", "line 02", &long_old, "line 04", "line 05", "line 06",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.set(2, &long_new);
        post.set(4, "line 05 changed");
        out.push(modify_scenario(
            "large/long-line",
            "large_file",
            "long-line.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Context boundaries ----------------
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(0, "LINE 01 CHANGED");
        out.push(modify_scenario(
            "context/change-first",
            "context_boundary",
            "context-first.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(9, "LINE 10 CHANGED");
        out.push(modify_scenario(
            "context/change-last",
            "context_boundary",
            "context-last.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(0, "LINE 01 CHANGED");
        post.set(9, "LINE 10 CHANGED");
        out.push(modify_scenario(
            "context/first-and-last",
            "context_boundary",
            "context-both.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &["line 01", "line 02", "line 03", "line 04", "line 05"],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.insert(post.lines.len(), "APPENDED A", "\n");
        post.insert(post.lines.len(), "APPENDED B", "\n");
        out.push(modify_scenario(
            "context/append-eof",
            "context_boundary",
            "context-append.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::uniform(
            &["line 01", "line 02", "line 03", "line 04", "line 05"],
            "\n",
            true,
        );
        let mut post = base.clone();
        post.insert(0, "PREPENDED A", "\n");
        post.insert(1, "PREPENDED B", "\n");
        out.push(modify_scenario(
            "context/prepend-bof",
            "context_boundary",
            "context-prepend.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    // ---------------- Pure add / pure delete / block changes ----------------
    {
        let base = Doc::uniform(
            &[
                "line 01", "line 02", "line 03", "line 04", "line 05", "line 06",
            ],
            "\n",
            true,
        );
        let mut post = base.clone();
        for i in (0..8).rev() {
            post.insert(3, &format!("ADDED {}", i + 1), "\n");
        }
        out.push(modify_scenario(
            "block/pure-add-8",
            "pure_add_delete",
            "pure-add.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(14);
        let mut post = base.clone();
        for idx in (3..11).rev() {
            post.remove(idx);
        }
        out.push(modify_scenario(
            "block/pure-delete-8",
            "pure_add_delete",
            "pure-delete.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(12);
        let mut post = base.clone();
        for idx in (3..9).rev() {
            post.remove(idx);
        }
        for i in (0..6).rev() {
            post.insert(3, &format!("REPLACED {}", i + 1), "\n");
        }
        out.push(modify_scenario(
            "block/replace-6-with-6",
            "pure_add_delete",
            "block-replace.txt",
            base.bytes(),
            post.bytes(),
        ));
    }
    {
        let base = Doc::numbered(10);
        let mut post = base.clone();
        post.set(1, "LINE 02 CHANGED");
        post.set(4, "LINE 05 CHANGED");
        post.set(8, "LINE 09 CHANGED");
        out.push(modify_scenario(
            "plain/multi-change-lf",
            "partial_line_overlap",
            "plain.txt",
            base.bytes(),
            post.bytes(),
        ));
    }

    out
}

// ---------------------------------------------------------------------------
// Prepared scenario + patch
// ---------------------------------------------------------------------------

struct PreparedScenario {
    scenario: Scenario,
    baseline: Baseline,
    patch_bytes: Vec<u8>,
    patch_text: String,
    patch: FilePatch,
}

fn expected_target_path(action: &Action) -> Option<String> {
    match action {
        Action::Modify { path, .. }
        | Action::NewText { path, .. }
        | Action::DeleteFile { path } => Some(path.clone()),
        Action::Rename { to, .. } => Some(to.clone()),
        Action::IndexOps { ops } => {
            if let Some(IndexOp::Set { path, .. }) = ops
                .iter()
                .rev()
                .find(|op| matches!(op, IndexOp::Set { .. }))
            {
                Some(path.clone())
            } else {
                match ops.last() {
                    Some(IndexOp::Remove { path }) => Some(path.clone()),
                    _ => None,
                }
            }
        }
        Action::SubmoduleDirty { path } => Some(path.clone()),
    }
}

fn prepare_scenario(repo: &mut Repo, scenario: Scenario) -> Result<PreparedScenario, String> {
    let mut baseline = repo.setup_baseline(&scenario.baseline)?;
    let patch_bytes = match &scenario.action {
        Action::Modify { path, post } => {
            repo.materialize_regular(&baseline)?;
            repo.write_worktree_file(path, post)?;
            repo.unstaged_diff_bytes()?
        }
        Action::NewText { path, post } => {
            repo.materialize_regular(&baseline)?;
            repo.write_worktree_file(path, post)?;
            repo.add_intent_to_add(path)?;
            let bytes = repo.unstaged_diff_bytes()?;
            repo.reset_index_to_head()?;
            bytes
        }
        Action::DeleteFile { path } => {
            repo.materialize_regular(&baseline)?;
            repo.remove_worktree_path(path)?;
            repo.unstaged_diff_bytes()?
        }
        Action::Rename {
            from,
            to,
            post,
            chmod_plus_x,
        } => {
            repo.materialize_regular(&baseline)?;
            repo.rename_worktree_path(from, to)?;
            if let Some(content) = post {
                repo.write_worktree_file(to, content)?;
            }
            repo.add_all()?;
            if *chmod_plus_x {
                repo.chmod_index_plus_x(to)?;
            }
            let bytes = repo.cached_diff_bytes()?;
            repo.reset_index_to_head()?;
            bytes
        }
        Action::IndexOps { ops } => {
            let mut lines = String::new();
            for op in ops {
                match op {
                    IndexOp::Set {
                        path,
                        mode,
                        content,
                    } => {
                        let sha = if *mode == 0o160000 {
                            String::from_utf8(content.clone())
                                .map_err(|e| format!("gitlink sha UTF-8: {e}"))?
                                .trim()
                                .to_string()
                        } else {
                            repo.blob_sha(content)?
                        };
                        lines.push_str(&format!("{:o} {} 0\t{}\n", mode, sha, path));
                    }
                    IndexOp::Remove { path } => {
                        lines.push_str(&format!(
                            "0 0000000000000000000000000000000000000000\t{}\n",
                            path
                        ));
                    }
                }
            }
            repo.update_index_info(&lines)?;
            let bytes = repo.cached_diff_bytes()?;
            repo.reset_index_to_head()?;
            bytes
        }
        Action::SubmoduleDirty { path } => {
            let nested_head = repo.create_dirty_submodule(
                path,
                "tracked.txt",
                b"nested baseline\n",
                b"nested dirty\n",
            )?;
            repo.amend_baseline_gitlink(&mut baseline, path, &nested_head)?;
            repo.unstaged_diff_bytes()?
        }
    };
    repo.reset_index_to_head()?;
    let patch_text = String::from_utf8(patch_bytes.clone())
        .map_err(|e| format!("scenario {} patch is not UTF-8: {e}", scenario.id))?;
    let files = parse_patch(&patch_text)
        .map_err(|e| format!("scenario {} parse patch: {e}\n{patch_text}", scenario.id))?;
    if files.len() != 1 {
        return Err(format!(
            "scenario {} expected one file patch, got {}:\n{}",
            scenario.id,
            files.len(),
            patch_text
        ));
    }
    let patch = files.into_iter().next().expect("len checked");
    if let Some(expected_target) = expected_target_path(&scenario.action)
        && patch.target_path() != Some(expected_target.as_str())
    {
        return Err(format!(
            "scenario {} target path mismatch: expected {expected_target:?}, got {:?}\n{}",
            scenario.id,
            patch.target_path(),
            patch_text
        ));
    }
    Ok(PreparedScenario {
        scenario,
        baseline,
        patch_bytes,
        patch_text,
        patch,
    })
}

// ---------------------------------------------------------------------------
// Case generation (selection patterns)
// ---------------------------------------------------------------------------

struct CaseSpec {
    id: String,
    selection: StageSelection,
    unstage_whole_staged: bool,
}

fn changed_positions(patch: &FilePatch) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        for (line_index, line) in hunk.lines.iter().enumerate() {
            if line.kind != LineKind::Context {
                out.push((hunk_index, line_index));
            }
        }
    }
    out
}

fn make_lines_selection(entries: &[(usize, usize)]) -> StageSelection {
    let mut map: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for &(hunk_index, line_index) in entries {
        map.entry(hunk_index).or_default().insert(line_index);
    }
    let hunks = map
        .into_iter()
        .map(|(hunk_index, line_indices)| HunkSelection {
            hunk_index,
            line_indices,
        })
        .collect();
    StageSelection::Lines(FileSelection { hunks })
}

fn context_positions(patch: &FilePatch) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        for (line_index, line) in hunk.lines.iter().enumerate() {
            if line.kind == LineKind::Context {
                out.push((hunk_index, line_index));
            }
        }
    }
    out
}

fn is_dirty_submodule_patch(patch: &FilePatch) -> bool {
    patch.hunks.iter().flat_map(|hunk| &hunk.lines).any(|line| {
        line.kind == LineKind::Addition
            && line.content.starts_with("Subproject commit ")
            && line.content.ends_with("-dirty")
    })
}

fn subproject_pointer_change(patch: &FilePatch) -> Option<(String, String)> {
    let mut old_sha = None;
    let mut new_sha = None;
    for hunk in &patch.hunks {
        for line in &hunk.lines {
            if let Some(rest) = line.content.strip_prefix("Subproject commit ") {
                match line.kind {
                    LineKind::Deletion => old_sha = Some(rest.to_string()),
                    LineKind::Addition => new_sha = Some(rest.to_string()),
                    LineKind::Context => {}
                }
            }
        }
    }
    match (old_sha, new_sha) {
        (Some(old), Some(new)) => Some((old, new)),
        _ => None,
    }
}

fn generate_cases(prepared: &PreparedScenario) -> Vec<CaseSpec> {
    let scenario_id = prepared.scenario.id;
    let category = prepared.scenario.category;
    let patch = &prepared.patch;
    let mut cases: Vec<CaseSpec> = Vec::new();
    let mut push = |label: &str, selection: StageSelection, unstage_whole_staged: bool| {
        cases.push(CaseSpec {
            id: format!("{scenario_id}/{label}"),
            selection,
            unstage_whole_staged,
        });
    };

    push("whole", StageSelection::WholeFile, false);

    if category == "submodule" {
        push(
            "lines-empty",
            StageSelection::Lines(FileSelection::default()),
            false,
        );
        push("hunks-empty", StageSelection::Hunks(Vec::new()), false);
        if !patch.hunks.is_empty() {
            let changed = changed_positions(patch);
            push("lines-all", make_lines_selection(&changed), false);
            push(
                "hunks-all",
                StageSelection::Hunks((0..patch.hunks.len()).collect()),
                false,
            );
            if is_dirty_submodule_patch(patch) {
                let additions: Vec<(usize, usize)> = changed
                    .iter()
                    .copied()
                    .filter(|&(h, l)| patch.hunks[h].lines[l].kind == LineKind::Addition)
                    .collect();
                let deletions: Vec<(usize, usize)> = changed
                    .iter()
                    .copied()
                    .filter(|&(h, l)| patch.hunks[h].lines[l].kind == LineKind::Deletion)
                    .collect();
                push("lines-add", make_lines_selection(&additions), false);
                push("lines-del", make_lines_selection(&deletions), false);
            } else {
                push("unstage-whole-staged", StageSelection::WholeFile, true);
            }
        }
        return cases;
    }

    if patch.is_binary {
        push("hunks-empty", StageSelection::Hunks(Vec::new()), false);
        push(
            "lines-empty",
            StageSelection::Lines(FileSelection::default()),
            false,
        );
        push("hunks-index-0", StageSelection::Hunks(vec![0]), false);
        return cases;
    }

    if patch.hunks.is_empty() {
        push(
            "lines-empty",
            StageSelection::Lines(FileSelection::default()),
            false,
        );
        push("hunks-empty", StageSelection::Hunks(Vec::new()), false);
        push("bad-hunk-index", StageSelection::Hunks(vec![0]), false);
        push("bad-line-index", make_lines_selection(&[(0, 0)]), false);
        push("unstage-whole-staged", StageSelection::WholeFile, true);
        return cases;
    }

    let changed = changed_positions(patch);
    let additions: Vec<(usize, usize)> = changed
        .iter()
        .copied()
        .filter(|&(h, l)| patch.hunks[h].lines[l].kind == LineKind::Addition)
        .collect();
    let deletions: Vec<(usize, usize)> = changed
        .iter()
        .copied()
        .filter(|&(h, l)| patch.hunks[h].lines[l].kind == LineKind::Deletion)
        .collect();
    let contexts = context_positions(patch);

    push("lines-all", make_lines_selection(&changed), false);
    push(
        "hunks-all",
        StageSelection::Hunks((0..patch.hunks.len()).collect()),
        false,
    );
    if !additions.is_empty() {
        push("lines-add", make_lines_selection(&additions), false);
    }
    if !deletions.is_empty() {
        push("lines-del", make_lines_selection(&deletions), false);
    }

    let rich = category != "symlink";
    if rich {
        if patch.hunks.len() >= 2 {
            for hunk_index in 0..patch.hunks.len() {
                push(
                    &format!("hunk-{hunk_index}"),
                    StageSelection::Hunks(vec![hunk_index]),
                    false,
                );
            }
            let mut reversed: Vec<usize> = (0..patch.hunks.len()).rev().collect();
            if let Some(&last) = reversed.last() {
                reversed.push(last);
            }
            push("hunks-rev-dup", StageSelection::Hunks(reversed), false);
            let first_hunk_changed: Vec<(usize, usize)> =
                changed.iter().copied().filter(|&(h, _)| h == 0).collect();
            if !first_hunk_changed.is_empty() {
                push(
                    "hunk-0-lines",
                    make_lines_selection(&first_hunk_changed),
                    false,
                );
            }
        }

        if changed.len() <= 3 {
            for (ordinal, &(h, l)) in changed.iter().enumerate() {
                let kind = match patch.hunks[h].lines[l].kind {
                    LineKind::Addition => "add",
                    LineKind::Deletion => "del",
                    LineKind::Context => unreachable!(),
                };
                push(
                    &format!("line-{}-{}-{}", ordinal + 1, kind, l),
                    make_lines_selection(&[(h, l)]),
                    false,
                );
            }
        } else {
            push("line-first", make_lines_selection(&[changed[0]]), false);
            push(
                "line-last",
                make_lines_selection(&[changed[changed.len() - 1]]),
                false,
            );
            if let Some(&pos) = additions.first()
                && pos != changed[0]
                && pos != changed[changed.len() - 1]
            {
                push("line-first-add", make_lines_selection(&[pos]), false);
            }
            if let Some(&pos) = deletions.first()
                && pos != changed[0]
                && pos != changed[changed.len() - 1]
                && deletions.first() != additions.first()
            {
                push("line-first-del", make_lines_selection(&[pos]), false);
            }
            let even: Vec<(usize, usize)> = changed
                .iter()
                .copied()
                .enumerate()
                .filter(|(i, _)| i % 2 == 0)
                .map(|(_, pos)| pos)
                .collect();
            let odd: Vec<(usize, usize)> = changed
                .iter()
                .copied()
                .enumerate()
                .filter(|(i, _)| i % 2 == 1)
                .map(|(_, pos)| pos)
                .collect();
            push("lines-even", make_lines_selection(&even), false);
            push("lines-odd", make_lines_selection(&odd), false);
            if changed.len() >= 5 {
                push(
                    "lines-mid",
                    make_lines_selection(&changed[1..changed.len() - 1]),
                    false,
                );
            }
        }

        if !contexts.is_empty() {
            push("context-only", make_lines_selection(&contexts), false);
            let first_hunk_context: Vec<(usize, usize)> =
                contexts.iter().copied().filter(|&(h, _)| h == 0).collect();
            let first_hunk_change = changed.iter().copied().find(|&(h, _)| h == 0);
            if let Some(change) = first_hunk_change {
                let mut entries = first_hunk_context;
                entries.push(change);
                push("lines-context-plus", make_lines_selection(&entries), false);
            }
        }
    } else {
        // Symlink fixtures keep to whole-file / whole-hunk / all-lines semantics.
        if !contexts.is_empty() {
            push("context-only", make_lines_selection(&contexts), false);
        }
        push(
            "hunks-all-rev",
            StageSelection::Hunks((0..patch.hunks.len()).rev().collect()),
            false,
        );
    }

    push("unstage-whole-staged", StageSelection::WholeFile, true);
    cases
}

// ---------------------------------------------------------------------------
// Independent expected-state model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorExpectation {
    Binary,
    Build,
    BadSelection,
}

enum StageExpectation {
    Applied(ExpectedIndex),
    NoOp,
    Error(ErrorExpectation),
}

fn hunk_has_changes(hunk: &diff_core::patch::Hunk) -> bool {
    hunk.lines.iter().any(|line| line.kind != LineKind::Context)
}

fn selected_changed_lines(
    patch: &FilePatch,
    selection: &StageSelection,
) -> Result<BTreeMap<usize, BTreeSet<usize>>, ErrorExpectation> {
    let mut selected: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    match selection {
        StageSelection::WholeFile => {
            for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
                for (line_index, line) in hunk.lines.iter().enumerate() {
                    if line.kind != LineKind::Context {
                        selected.entry(hunk_index).or_default().insert(line_index);
                    }
                }
            }
        }
        StageSelection::Hunks(indices) => {
            for &hunk_index in indices {
                if hunk_index >= patch.hunks.len() {
                    return Err(ErrorExpectation::BadSelection);
                }
            }
            let mut unique: BTreeSet<usize> = indices.iter().copied().collect();
            for hunk_index in std::mem::take(&mut unique) {
                let hunk = &patch.hunks[hunk_index];
                if !hunk_has_changes(hunk) {
                    continue;
                }
                for (line_index, line) in hunk.lines.iter().enumerate() {
                    if line.kind != LineKind::Context {
                        selected.entry(hunk_index).or_default().insert(line_index);
                    }
                }
            }
        }
        StageSelection::Lines(file_selection) => {
            for hunk_selection in &file_selection.hunks {
                let hunk = patch
                    .hunks
                    .get(hunk_selection.hunk_index)
                    .ok_or(ErrorExpectation::BadSelection)?;
                for &line_index in &hunk_selection.line_indices {
                    if line_index >= hunk.lines.len() {
                        return Err(ErrorExpectation::BadSelection);
                    }
                    if hunk.lines[line_index].kind != LineKind::Context {
                        selected
                            .entry(hunk_selection.hunk_index)
                            .or_default()
                            .insert(line_index);
                    }
                }
            }
        }
    }
    selected.retain(|_, lines| !lines.is_empty());
    Ok(selected)
}

fn selection_covers_all_changes(
    patch: &FilePatch,
    selected: &BTreeMap<usize, BTreeSet<usize>>,
) -> bool {
    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let selected_in_hunk = selected.get(&hunk_index);
        for (line_index, line) in hunk.lines.iter().enumerate() {
            if line.kind != LineKind::Context
                && !selected_in_hunk.is_some_and(|set| set.contains(&line_index))
            {
                return false;
            }
        }
    }
    true
}

fn validate_no_newline_rules(
    patch: &FilePatch,
    selected: &BTreeMap<usize, BTreeSet<usize>>,
) -> Result<(), ErrorExpectation> {
    for (hunk_index, chosen) in selected {
        let hunk = &patch.hunks[*hunk_index];
        for &line_index in chosen {
            let line = &hunk.lines[line_index];
            if line.kind != LineKind::Addition {
                continue;
            }
            let previous_old = hunk.lines[..line_index]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, previous)| previous.kind != LineKind::Addition);
            if let Some((previous_index, previous_line)) = previous_old {
                let removed =
                    previous_line.kind == LineKind::Deletion && chosen.contains(&previous_index);
                if previous_line.no_newline && !removed {
                    return Err(ErrorExpectation::Build);
                }
            }
        }
    }
    Ok(())
}

fn split_git_lines(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            lines.push(bytes[start..=index].to_vec());
            start = index + 1;
        }
    }
    if start < bytes.len() {
        lines.push(bytes[start..].to_vec());
    }
    lines
}

fn reconstruct_content(
    base: &[u8],
    patch: &FilePatch,
    selected: &BTreeMap<usize, BTreeSet<usize>>,
) -> Result<Vec<u8>, String> {
    let old_lines = split_git_lines(base);
    let old_count = old_lines.len();
    let mut deleted_old: BTreeSet<usize> = BTreeSet::new();
    let mut additions_at: BTreeMap<usize, Vec<Vec<u8>>> = BTreeMap::new();

    for (hunk_index, hunk) in patch.hunks.iter().enumerate() {
        let chosen = selected.get(&hunk_index);
        let mut slot = if hunk.old_count == 0 {
            hunk.old_start as usize
        } else {
            (hunk.old_start as usize).saturating_sub(1)
        };
        for (line_index, line) in hunk.lines.iter().enumerate() {
            let is_selected = chosen.is_some_and(|set| set.contains(&line_index));
            match line.kind {
                LineKind::Context => {
                    slot += 1;
                }
                LineKind::Deletion => {
                    if is_selected {
                        deleted_old.insert(slot + 1);
                    }
                    slot += 1;
                }
                LineKind::Addition => {
                    if is_selected {
                        let mut raw = line.content.as_bytes().to_vec();
                        if !line.no_newline {
                            raw.push(b'\n');
                        }
                        additions_at.entry(slot).or_default().push(raw);
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for (slot, old_line) in old_lines.iter().enumerate() {
        if let Some(additions) = additions_at.get(&slot) {
            for addition in additions {
                out.extend_from_slice(addition);
            }
        }
        if !deleted_old.contains(&(slot + 1)) {
            out.extend_from_slice(old_line);
        }
    }
    if let Some(additions) = additions_at.get(&old_count) {
        for addition in additions {
            out.extend_from_slice(addition);
        }
    }
    Ok(out)
}

fn expected_for_stage(
    repo: &mut Repo,
    baseline: &Baseline,
    patch: &FilePatch,
    selection: &StageSelection,
) -> Result<StageExpectation, String> {
    if patch.is_binary {
        return Ok(StageExpectation::Error(ErrorExpectation::Binary));
    }
    if is_dirty_submodule_patch(patch) {
        return Ok(StageExpectation::NoOp);
    }
    let selected = match selected_changed_lines(patch, selection) {
        Ok(selected) => selected,
        Err(err) => return Ok(StageExpectation::Error(err)),
    };
    let whole_file = matches!(selection, StageSelection::WholeFile);
    let has_selected_changes = !selected.is_empty();
    let has_metadata =
        patch.is_new_file || patch.is_deleted || patch.is_rename || patch.has_mode_change();
    if !has_selected_changes && !(whole_file && has_metadata) {
        return Ok(StageExpectation::NoOp);
    }
    if let Err(err) = validate_no_newline_rules(patch, &selected) {
        return Ok(StageExpectation::Error(err));
    }

    let old_path = patch
        .old_path
        .as_deref()
        .or(patch.new_path.as_deref())
        .unwrap_or("");
    let new_path = patch
        .new_path
        .as_deref()
        .or(patch.old_path.as_deref())
        .unwrap_or("");

    if let Some((_old_sha, new_sha)) = subproject_pointer_change(patch) {
        let mut expected = baseline.expected_index();
        let mode = baseline
            .entries
            .get(old_path)
            .map(|entry| entry.mode)
            .unwrap_or(0o160000);
        let selects_addition = selected.iter().any(|(&hunk_index, lines)| {
            lines.iter().any(|&line_index| {
                patch.hunks[hunk_index].lines[line_index].kind == LineKind::Addition
            })
        });
        if !selects_addition {
            return Err("test model: gitlink selection without the new commit line".to_string());
        }
        expected.insert(new_path.to_string(), ExpectedEntry { mode, sha: new_sha });
        return Ok(StageExpectation::Applied(expected));
    }

    let base_content: Vec<u8> = if patch.is_new_file {
        Vec::new()
    } else {
        baseline.blob(old_path)?.to_vec()
    };
    let new_bytes = reconstruct_content(&base_content, patch, &selected)?;
    let mut expected = baseline.expected_index();

    if patch.is_deleted && selection_covers_all_changes(patch, &selected) {
        expected.remove(old_path);
        return Ok(StageExpectation::Applied(expected));
    }

    if patch.is_new_file {
        let mode = patch.new_file_mode.or(patch.new_mode).unwrap_or(0o100644);
        let sha = repo.blob_sha(&new_bytes)?;
        expected.insert(new_path.to_string(), ExpectedEntry { mode, sha });
        return Ok(StageExpectation::Applied(expected));
    }

    let base_entry = baseline
        .entries
        .get(old_path)
        .ok_or_else(|| format!("baseline is missing path {old_path:?}"))?
        .clone();
    let mode = if whole_file && patch.has_mode_change() {
        patch.new_mode.unwrap_or(base_entry.mode)
    } else {
        base_entry.mode
    };
    let sha = repo.blob_sha(&new_bytes)?;
    if patch.is_rename {
        expected.remove(old_path);
        expected.insert(new_path.to_string(), ExpectedEntry { mode, sha });
    } else {
        expected.insert(new_path.to_string(), ExpectedEntry { mode, sha });
    }
    Ok(StageExpectation::Applied(expected))
}

// ---------------------------------------------------------------------------
// Case execution
// ---------------------------------------------------------------------------

fn describe_selection(selection: &StageSelection) -> String {
    format!("{selection:?}")
}

fn run_case(
    repo: &mut Repo,
    prepared: &PreparedScenario,
    case: &CaseSpec,
    simulate_fail: bool,
) -> Result<(), String> {
    let patch = &prepared.patch;
    let baseline = &prepared.baseline;

    if case.unstage_whole_staged {
        let full_plan = expected_for_stage(repo, baseline, patch, &StageSelection::WholeFile)?;
        let StageExpectation::Applied(full_index) = full_plan else {
            return Err(
                "internal: whole-file unstage replay requires an applicable whole patch".into(),
            );
        };
        repo.apply_cached_patch(&prepared.patch_bytes)?;
        repo.verify_golden(baseline, &full_index)?;
        let request = StageRequest::new(patch, StageSelection::WholeFile);
        let outcome = unstage(repo.path(), &request)
            .map_err(|err| format!("unstage whole-from-staged failed: {err}"))?;
        if !matches!(outcome, StageOutcome::Applied { .. }) {
            return Err(format!(
                "unstage whole-from-staged expected Applied, got {outcome:?}"
            ));
        }
        if simulate_fail {
            return Err("simulated failure injected (--force-fail)".into());
        }
        repo.verify_golden(baseline, &baseline.expected_index())?;
        return Ok(());
    }

    let plan = expected_for_stage(repo, baseline, patch, &case.selection)?;
    match plan {
        StageExpectation::Applied(expected) => {
            let request = StageRequest::new(patch, case.selection.clone());
            let outcome =
                stage(repo.path(), &request).map_err(|err| format!("stage failed: {err}"))?;
            if !matches!(outcome, StageOutcome::Applied { .. }) {
                return Err(format!("expected StageOutcome::Applied, got {outcome:?}"));
            }
            if simulate_fail {
                return Err("simulated failure injected after stage (--force-fail)".into());
            }
            repo.verify_golden(baseline, &expected)?;
            let request = StageRequest::new(patch, case.selection.clone());
            let outcome = unstage(repo.path(), &request)
                .map_err(|err| format!("unstage after stage failed: {err}"))?;
            if !matches!(outcome, StageOutcome::Applied { .. }) {
                return Err(format!(
                    "expected unstage StageOutcome::Applied, got {outcome:?}"
                ));
            }
            repo.verify_golden(baseline, &baseline.expected_index())?;
        }
        StageExpectation::NoOp => {
            let request = StageRequest::new(patch, case.selection.clone());
            let outcome = stage(repo.path(), &request)
                .map_err(|err| format!("stage no-op request failed: {err}"))?;
            if !matches!(outcome, StageOutcome::NoOp) {
                return Err(format!("expected StageOutcome::NoOp, got {outcome:?}"));
            }
            if simulate_fail {
                return Err("simulated failure injected on no-op case (--force-fail)".into());
            }
            repo.verify_golden(baseline, &baseline.expected_index())?;
        }
        StageExpectation::Error(kind) => {
            let request = StageRequest::new(patch, case.selection.clone());
            let result = stage(repo.path(), &request);
            let matches_error = matches!(
                (kind, &result),
                (ErrorExpectation::Binary, Err(StageError::Binary { .. }))
                    | (ErrorExpectation::Build, Err(StageError::Build(_)))
                    | (
                        ErrorExpectation::BadSelection,
                        Err(StageError::BadSelection(_))
                    )
            );
            if !matches_error {
                return Err(format!(
                    "expected {kind:?} error, got {}",
                    match &result {
                        Ok(outcome) => format!("Ok({outcome:?})"),
                        Err(err) => format!("Err({err})"),
                    }
                ));
            }
            if simulate_fail {
                return Err(format!(
                    "simulated failure injected on {:?} error case (--force-fail)",
                    kind
                ));
            }
            repo.verify_golden(baseline, &baseline.expected_index())?;
        }
    }
    Ok(())
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic with non-string payload".to_string()
    }
}

fn run_single_case(
    repo: &mut Repo,
    prepared: &PreparedScenario,
    case: &CaseSpec,
    simulate_fail: bool,
) -> Result<(), String> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_case(repo, prepared, case, simulate_fail)
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(payload) => Err(format!("panic: {}", panic_message(payload))),
    }
}

// ---------------------------------------------------------------------------
// Harness CLI
// ---------------------------------------------------------------------------

struct HarnessOptions {
    only_case: Option<String>,
    list: bool,
    force_fail: Option<String>,
    help: bool,
    verbose: bool,
    jobs: usize,
}

fn parse_args() -> Result<HarnessOptions, String> {
    let mut options = HarnessOptions {
        only_case: std::env::var("BOSK_STAGING_GOLDEN_CASE")
            .ok()
            .filter(|s| !s.is_empty()),
        list: false,
        force_fail: std::env::var("BOSK_STAGING_GOLDEN_FORCE_FAIL")
            .ok()
            .filter(|s| !s.is_empty()),
        help: false,
        verbose: std::env::var("BOSK_STAGING_GOLDEN_VERBOSE")
            .ok()
            .is_some_and(|v| v != "0" && !v.is_empty()),
        jobs: std::env::var("BOSK_STAGING_GOLDEN_JOBS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get().min(6))
                    .unwrap_or(4)
            }),
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--case" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--case requires a case id".to_string())?;
                options.only_case = Some(value.clone());
                i += 2;
            }
            "--force-fail" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--force-fail requires a case id".to_string())?;
                options.force_fail = Some(value.clone());
                i += 2;
            }
            "--list" => {
                options.list = true;
                i += 1;
            }
            "--verbose" => {
                options.verbose = true;
                i += 1;
            }
            "--jobs" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--jobs requires a positive integer".to_string())?;
                options.jobs = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("invalid --jobs value {value:?}"))?;
                i += 2;
            }
            "--help" | "-h" => {
                options.help = true;
                i += 1;
            }
            other => {
                if let Some(value) = other.strip_prefix("--case=") {
                    options.only_case = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--force-fail=") {
                    options.force_fail = Some(value.to_string());
                } else if let Some(value) = other.strip_prefix("--jobs=") {
                    options.jobs = value
                        .parse::<usize>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| format!("invalid --jobs value {value:?}"))?;
                }
                // Tolerate libtest flags such as --nocapture / --test-threads=N.
                i += 1;
            }
        }
    }
    Ok(options)
}

fn print_help() {
    println!(
        "staging_golden_500 — 500+ staging boundary fixture golden suite\n\n\
         Usage:\n  \
           cargo test -p diff-core --test staging_golden_500\n  \
           cargo test -p diff-core --test staging_golden_500 -- --case \"<case-id>\"\n  \
           cargo test -p diff-core --test staging_golden_500 -- --list\n  \
           cargo test -p diff-core --test staging_golden_500 -- --force-fail \"<case-id>\"\n\n\
         Environment:\n  \
           BOSK_STAGING_GOLDEN_CASE=<case-id>   replay a single case\n  \
           BOSK_STAGING_GOLDEN_VERBOSE=1        print every passing case\n  \
           BOSK_STAGING_GOLDEN_JOBS=<n>         parallel scenario workers (default min(cores, 6))\n  \
           BOSK_GOLDEN_FAILURE_DIR=<dir>        override failure dump dir\n  \
           BOSK_WORKSPACE_ROOT=<dir>            workspace root for target/ lookup"
    );
}

struct ScenarioRun {
    index: usize,
    id: String,
    category: String,
    count: usize,
    passed: usize,
    failed: usize,
    elapsed: Duration,
    verbose_ok: Vec<String>,
    failure_lines: Vec<String>,
    failed_ids: Vec<String>,
}

fn run_scenario_worker(
    repo: &mut Repo,
    index: usize,
    scenario: Scenario,
    force_fail: Option<&str>,
    verbose: bool,
) -> ScenarioRun {
    let started = Instant::now();
    let id = scenario.id.to_string();
    let category = scenario.category.to_string();
    let prepared = match prepare_scenario(repo, scenario) {
        Ok(prepared) => prepared,
        Err(err) => {
            let fake_id = format!("{id}/__setup__");
            let mut failure_lines = vec![format!("[FAIL] {fake_id}\n{err}")];
            match dump_fixture(
                repo,
                &FailureMeta {
                    category: &category,
                    scenario_id: &id,
                    case_id: &fake_id,
                    error: &err,
                    selection: "scenario setup",
                    patch: "",
                },
            ) {
                Ok(dir) => {
                    failure_lines.push(format!("fixture dumped to {}", dir.display()));
                    failure_lines.push(format!(
                        "replay: cargo test -p diff-core --test staging_golden_500 -- --case \"{fake_id}\""
                    ));
                }
                Err(dump_err) => {
                    failure_lines.push(format!("failed to dump fixture: {dump_err}"));
                }
            }
            return ScenarioRun {
                index,
                id,
                category,
                count: 1,
                passed: 0,
                failed: 1,
                elapsed: started.elapsed(),
                verbose_ok: Vec::new(),
                failure_lines,
                failed_ids: vec![fake_id],
            };
        }
    };
    let cases = generate_cases(&prepared);
    let count = cases.len();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut verbose_ok = Vec::new();
    let mut failure_lines = Vec::new();
    let mut failed_ids = Vec::new();
    for case in &cases {
        let simulate_fail = force_fail.is_some_and(|target| target == case.id);
        match run_single_case(repo, &prepared, case, simulate_fail) {
            Ok(()) => {
                passed += 1;
                if verbose {
                    verbose_ok.push(format!("[ok] {}", case.id));
                }
            }
            Err(err) => {
                failed += 1;
                failed_ids.push(case.id.clone());
                let selection = describe_selection(&case.selection);
                failure_lines.push(format!("[FAIL] {}\n{err}", case.id));
                match dump_fixture(
                    repo,
                    &FailureMeta {
                        category: &category,
                        scenario_id: &id,
                        case_id: &case.id,
                        error: &err,
                        selection: &selection,
                        patch: &prepared.patch_text,
                    },
                ) {
                    Ok(dir) => {
                        failure_lines.push(format!("fixture dumped to {}", dir.display()));
                        failure_lines.push(format!(
                            "replay: cargo test -p diff-core --test staging_golden_500 -- --case \"{}\"",
                            case.id
                        ));
                    }
                    Err(dump_err) => {
                        failure_lines.push(format!("failed to dump fixture: {dump_err}"));
                    }
                }
                let _ = repo.reset_index_to_head();
            }
        }
    }
    ScenarioRun {
        index,
        id,
        category,
        count,
        passed,
        failed,
        elapsed: started.elapsed(),
        verbose_ok,
        failure_lines,
        failed_ids,
    }
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("staging_golden_500: {err}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), String> {
    let options = parse_args()?;
    if options.help {
        print_help();
        return Ok(());
    }
    let scenarios = scenario_list();
    let mut repo = Repo::init()?;
    let started = Instant::now();

    if options.list {
        let mut total = 0usize;
        let mut rows: Vec<(String, String, usize)> = Vec::new();
        for scenario in scenarios {
            let prepared = match prepare_scenario(&mut repo, scenario) {
                Ok(prepared) => prepared,
                Err(err) => {
                    return Err(format!("fixture setup failed while listing: {err}"));
                }
            };
            let cases = generate_cases(&prepared);
            for case in &cases {
                println!("{}\t{}", case.id, prepared.scenario.category);
            }
            total += cases.len();
            rows.push((
                prepared.scenario.category.to_string(),
                prepared.scenario.id.to_string(),
                cases.len(),
            ));
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (category, _, count) in &rows {
            *counts.entry(category.clone()).or_default() += count;
        }
        println!();
        println!("total cases: {total}");
        for (category, count) in &counts {
            println!("{category}: {count}");
        }
        if total < 500 {
            return Err(format!("expected at least 500 cases, got {total}"));
        }
        return Ok(());
    }

    if let Some(only) = options.only_case.as_deref() {
        let Some(scenario) = scenarios
            .into_iter()
            .find(|scenario| only.starts_with(&format!("{}/", scenario.id)))
        else {
            return Err(format!(
                "case {only:?} not found; run with --list to see available case ids"
            ));
        };
        let scenario_id = scenario.id;
        let category = scenario.category;
        let prepared = prepare_scenario(&mut repo, scenario)
            .map_err(|err| format!("prepare scenario {scenario_id}: {err}"))?;
        let cases = generate_cases(&prepared);
        let Some(case) = cases.into_iter().find(|case| case.id == only) else {
            return Err(format!(
                "case {only:?} not found in scenario {scenario_id}; run with --list to see available case ids"
            ));
        };
        let simulate_fail = options.force_fail.as_deref() == Some(case.id.as_str());
        match run_single_case(&mut repo, &prepared, &case, simulate_fail) {
            Ok(()) => {
                println!(
                    "[ok] {} ({}) in {:.1?}",
                    case.id,
                    category,
                    started.elapsed()
                );
                Ok(())
            }
            Err(err) => {
                let selection = describe_selection(&case.selection);
                let dir = dump_fixture(
                    &repo,
                    &FailureMeta {
                        category,
                        scenario_id,
                        case_id: &case.id,
                        error: &err,
                        selection: &selection,
                        patch: &prepared.patch_text,
                    },
                )?;
                eprintln!("[FAIL] {}\n{err}", case.id);
                eprintln!("fixture dumped to {}", display_path(&dir));
                eprintln!(
                    "replay: cargo test -p diff-core --test staging_golden_500 -- --case \"{}\"",
                    case.id
                );
                Err(format!("case {} failed", case.id))
            }
        }
    } else {
        let total_scenarios = scenarios.len();
        let jobs = options.jobs.min(total_scenarios.max(1)).max(1);
        let force_fail = options.force_fail.as_deref();
        let verbose = options.verbose;
        let scenario_ref = &scenarios;
        let mut runs: Vec<ScenarioRun> =
            std::thread::scope(|scope| -> Result<Vec<ScenarioRun>, String> {
                let mut handles = Vec::new();
                for worker in 0..jobs {
                    let handle = scope.spawn(move || -> Result<Vec<ScenarioRun>, String> {
                        let mut repo = Repo::init()?;
                        let mut local_runs = Vec::new();
                        for (index, scenario) in scenario_ref.iter().enumerate() {
                            if index % jobs != worker {
                                continue;
                            }
                            local_runs.push(run_scenario_worker(
                                &mut repo,
                                index,
                                scenario.clone(),
                                force_fail,
                                verbose,
                            ));
                        }
                        Ok(local_runs)
                    });
                    handles.push(handle);
                }
                let mut collected = Vec::new();
                for handle in handles {
                    match handle.join() {
                        Ok(result) => collected.extend(result?),
                        Err(payload) => {
                            return Err(format!(
                                "worker thread panicked: {}",
                                panic_message(payload)
                            ));
                        }
                    }
                }
                Ok(collected)
            })?;
        runs.sort_by_key(|run| run.index);

        let mut total_cases = 0usize;
        let mut passed_cases = 0usize;
        let mut failed_cases = 0usize;
        let mut category_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut failures: Vec<String> = Vec::new();
        for run in &runs {
            for line in &run.verbose_ok {
                println!("{line}");
            }
            total_cases += run.count;
            passed_cases += run.passed;
            failed_cases += run.failed;
            *category_counts.entry(run.category.clone()).or_default() += run.count;
            failures.extend(run.failed_ids.iter().cloned());
            if run.failed == 0 {
                println!(
                    "[ok] {} ({}): {} cases in {:.1?}",
                    run.id, run.category, run.count, run.elapsed
                );
            } else {
                println!(
                    "[FAIL] {} ({}): {}/{} cases failed in {:.1?}",
                    run.id, run.category, run.failed, run.count, run.elapsed
                );
                for line in &run.failure_lines {
                    eprintln!("{line}");
                }
            }
        }

        let elapsed = started.elapsed();
        println!();
        println!(
            "staging_golden_500: {passed_cases}/{} cases passed, {failed_cases} failed across {} scenarios ({} workers)",
            total_cases, total_scenarios, jobs
        );
        println!("category distribution:");
        for (category, count) in &category_counts {
            println!("  {category}: {count}");
        }
        println!("fixtures total: {total_cases}");
        println!("elapsed: {}", format_duration(elapsed));
        if total_cases < 500 {
            return Err(format!(
                "fixture library must contain at least 500 cases, found {total_cases}"
            ));
        }
        if !failures.is_empty() {
            return Err(format!(
                "{} case(s) failed: {}",
                failures.len(),
                failures.join(", ")
            ));
        }
        Ok(())
    }
}

fn display_path(path: &std::path::Path) -> String {
    path.display().to_string()
}

fn format_duration(duration: Duration) -> String {
    format!("{:.2}s", duration.as_secs_f64())
}
