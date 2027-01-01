mod common;

use common::TestRepo;
use conflict::{
    ConflictHunk, HunkChoice, OperationKind, analyze_three_way, apply_resolution,
    apply_resolved_file, continue_operation, detect_conflict_state, list_conflicts,
    read_three_way_file, read_three_way_file_with_limit, resolve_all_ours, resolve_all_theirs,
    resolve_file, stage_resolved,
};

fn setup_add_add_conflict() -> TestRepo {
    let repo = TestRepo::init();
    repo.write_file("seed.txt", "seed\n");
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("new.txt", "feature add\n");
    repo.commit_all("feature adds new file");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("new.txt", "main add\n");
    repo.commit_all("main adds new file");
    let output = repo.git_fail(&["merge", "feature"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT") && combined.contains("add/add"),
        "expected add/add conflict, got:\n{combined}"
    );
    repo
}

fn setup_delete_modify_conflict() -> TestRepo {
    let repo = TestRepo::init();
    repo.write_file("victim.txt", "v1\nv2\nv3\n");
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.remove_file("victim.txt");
    repo.commit_all("feature deletes victim");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("victim.txt", "v1\nv2 main\nv3\n");
    repo.commit_all("main modifies victim");
    let output = repo.git_fail(&["merge", "feature"]);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("CONFLICT") && combined.contains("modify/delete"),
        "expected modify/delete conflict, got:\n{combined}"
    );
    repo
}

#[test]
fn add_add_conflict_has_no_base_stage_and_resolves_with_both() {
    let repo = setup_add_add_conflict();
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.path, "new.txt");
    assert_eq!(entry.base_oid, None, "add/add has no stage 1 base");
    assert!(entry.ours_oid.is_some());
    assert!(entry.theirs_oid.is_some());

    let twf = read_three_way_file(repo.path(), "new.txt").unwrap();
    assert_eq!(twf.base, None);
    assert_eq!(twf.ours.as_deref(), Some("main add\n"));
    assert_eq!(twf.theirs.as_deref(), Some("feature add\n"));

    let analysis = analyze_three_way(&twf);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 0..0,
            ours_range: 0..1,
            theirs_range: 0..1,
        }]
    );

    let resolved = resolve_file(&twf, &[HunkChoice::BothOursThenTheirs]);
    assert!(resolved.complete);
    assert!(!resolved.deleted);
    assert_eq!(resolved.content, "main add\nfeature add\n");

    apply_resolution(repo.path(), "new.txt", &resolved.content).unwrap();
    assert_eq!(repo.read_file("new.txt"), "main add\nfeature add\n");
    // add/add 冲突的未暂存态是 AA（仍未被自动 stage）。
    assert_eq!(repo.status_for("new.txt"), "AA new.txt\n");
    assert!(!repo.unmerged().trim().is_empty());

    let stage = stage_resolved(repo.path(), "new.txt").unwrap();
    assert_eq!(stage.argv, vec!["add", "--", "new.txt"]);
    assert!(repo.unmerged().trim().is_empty());
    // HEAD (main) 已有 new.txt，合并后的内容相对 HEAD 是修改。
    assert_eq!(repo.status_for("new.txt"), "M  new.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(
        repo.git_ok(&["show", "HEAD:new.txt"]),
        "main add\nfeature add\n"
    );
}

#[test]
fn delete_modify_missing_theirs_stage_resolves_to_kept_modified_file() {
    let repo = setup_delete_modify_conflict();
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    let entries = list_conflicts(repo.path()).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.path, "victim.txt");
    assert!(entry.base_oid.is_some());
    assert!(entry.ours_oid.is_some());
    assert_eq!(entry.theirs_oid, None, "feature deleted the file");

    let twf = read_three_way_file(repo.path(), "victim.txt").unwrap();
    assert_eq!(twf.base.as_deref(), Some("v1\nv2\nv3\n"));
    assert_eq!(twf.ours.as_deref(), Some("v1\nv2 main\nv3\n"));
    assert_eq!(twf.theirs, None);

    let analysis = analyze_three_way(&twf);
    assert_eq!(
        analysis.hunks,
        vec![ConflictHunk {
            id: 0,
            base_range: 0..3,
            ours_range: 0..3,
            theirs_range: 0..0,
        }]
    );
    let deleted = resolve_all_theirs(&twf);
    assert!(deleted.deleted);
    assert_eq!(deleted.content, "");

    let kept = resolve_all_ours(&twf);
    assert!(kept.complete);
    assert!(!kept.deleted);
    assert_eq!(kept.content, "v1\nv2 main\nv3\n");

    apply_resolved_file(repo.path(), &kept).unwrap();
    assert_eq!(repo.read_file("victim.txt"), "v1\nv2 main\nv3\n");
    let status_before = repo.status_for("victim.txt");
    assert!(
        status_before.contains("victim.txt") && status_before.starts_with("UD"),
        "expected modify/delete unmerged status (UD), got {status_before:?}"
    );
    assert!(!repo.unmerged().trim().is_empty());

    stage_resolved(repo.path(), "victim.txt").unwrap();
    assert!(repo.unmerged().trim().is_empty());
    // 保留 ours 且 ours 内容等于 HEAD (main) 的版本：暂存后相对 HEAD 无差异。
    assert_eq!(repo.status_for("victim.txt"), "");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert_eq!(repo.read_file("victim.txt"), "v1\nv2 main\nv3\n");
    assert_eq!(
        repo.git_ok(&["show", "HEAD:victim.txt"]),
        "v1\nv2 main\nv3\n"
    );
}

#[test]
fn delete_modify_resolving_to_deletion_removes_file_then_stages_deletion() {
    let repo = setup_delete_modify_conflict();
    let twf = read_three_way_file(repo.path(), "victim.txt").unwrap();
    let deleted = resolve_all_theirs(&twf);
    assert!(deleted.complete);
    assert!(deleted.deleted);
    assert_eq!(deleted.content, "");

    apply_resolved_file(repo.path(), &deleted).unwrap();
    assert!(!repo.path().join("victim.txt").exists());
    let status_before = repo.status_for("victim.txt");
    assert!(
        status_before.contains("victim.txt") && status_before.starts_with("UD"),
        "expected unmerged modify/delete status before staging, got {status_before:?}"
    );
    assert!(!repo.unmerged().trim().is_empty());

    let stage = stage_resolved(repo.path(), "victim.txt").unwrap();
    assert_eq!(stage.argv, vec!["add", "--", "victim.txt"]);
    assert!(repo.unmerged().trim().is_empty());
    assert_eq!(repo.status_for("victim.txt"), "D  victim.txt\n");
    assert_eq!(
        detect_conflict_state(repo.path()).unwrap().map(|s| s.kind),
        Some(OperationKind::Merge)
    );

    continue_operation(repo.path(), OperationKind::Merge).unwrap();
    assert_eq!(detect_conflict_state(repo.path()).unwrap(), None);
    assert_eq!(repo.status_porcelain(), "");
    assert!(!repo.path().join("victim.txt").exists());
    let cat = repo.run_git(&["cat-file", "-e", "HEAD:victim.txt"]);
    assert!(
        !cat.status.success(),
        "deleted file must not exist in merge commit"
    );
}

#[test]
fn read_three_way_rejects_large_and_binary_blobs() {
    let repo = TestRepo::init();
    repo.write_file("big.txt", "0123456789\n");
    repo.commit_all("base");
    repo.git_ok(&["switch", "-c", "feature"]);
    repo.write_file("big.txt", "0123456789\nfeature\n");
    repo.commit_all("feature");
    repo.git_ok(&["switch", "main"]);
    repo.write_file("big.txt", "0123456789\nmain\n");
    repo.commit_all("main");
    repo.git_fail(&["merge", "feature"]);

    let err = read_three_way_file_with_limit(repo.path(), "big.txt", 4).unwrap_err();
    assert!(
        matches!(err, conflict::ConflictError::BlobTooLarge { limit: 4, .. }),
        "unexpected error: {err:?}"
    );
    // 默认上限 512 KiB 下正常读取。
    let twf = read_three_way_file(repo.path(), "big.txt").unwrap();
    assert!(twf.ours.is_some());

    // 构造一个二进制冲突文件（NUL 字节）应被拒绝为 BlobNotText。
    let binary_repo = TestRepo::init();
    std::fs::write(binary_repo.path().join("raw.bin"), b"base\0bin\n").unwrap();
    binary_repo.commit_all("add binary base");
    binary_repo.git_ok(&["switch", "-c", "bin-feature"]);
    std::fs::write(binary_repo.path().join("raw.bin"), b"feature\0bin\n").unwrap();
    binary_repo.commit_all("binary feature");
    binary_repo.git_ok(&["switch", "main"]);
    std::fs::write(binary_repo.path().join("raw.bin"), b"main\0bin\n").unwrap();
    binary_repo.commit_all("binary main");
    binary_repo.git_fail(&["merge", "bin-feature"]);
    let err = read_three_way_file(binary_repo.path(), "raw.bin").unwrap_err();
    assert!(
        matches!(err, conflict::ConflictError::BlobNotText { .. }),
        "unexpected error: {err:?}"
    );
}
