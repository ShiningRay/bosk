mod common;

use std::fs;
use std::time::Instant;

use common::{TempWorkspace, same_path};
use workspace_scan::{ScanConfig, WorkspaceScanner};

/// 10 万目录 + 30 个仓库的首次扫描基准（docs/plan.md §10.2 预算 < 5s）。
///
/// 默认 `cargo test` 不运行（创建/删除 10 万目录耗时远高于扫描本身）；
/// 显式执行：
/// `cargo test -p workspace-scan --release bench_100k -- --ignored --nocapture`
#[test]
#[ignore = "100k-directory benchmark; run explicitly with --release --ignored --nocapture"]
fn bench_100k_dirs_under_5s() {
    let ws = TempWorkspace::new("bench-100k");
    let build_started = Instant::now();

    // 50 个一级目录 × 50 个二级目录 = 2,500 个容器目录；
    // 每个二级目录下 40 个叶子目录 = 100,000 个叶子目录。
    // 其中 30 个叶子目录带 `.git` 目录，作为仓库根。
    let top_count = 50usize;
    let mid_count = 50usize;
    let leaf_count = 40usize;
    let repo_stride = (top_count * mid_count * leaf_count) / 30;
    let mut leaf_index = 0usize;
    let mut repo_leaf_indices = Vec::new();
    for top in 0..top_count {
        let top_dir = ws.mkdir(&format!("t{top:02}"));
        for mid in 0..mid_count {
            let mid_dir = top_dir.join(format!("m{mid:02}"));
            fs::create_dir(&mid_dir).unwrap();
            for leaf in 0..leaf_count {
                let leaf_dir = mid_dir.join(format!("l{leaf:02}"));
                fs::create_dir(&leaf_dir).unwrap();
                leaf_index += 1;
                if leaf_index.is_multiple_of(repo_stride) && repo_leaf_indices.len() < 30 {
                    fs::create_dir(leaf_dir.join(".git")).unwrap();
                    repo_leaf_indices.push(leaf_index);
                }
            }
        }
    }
    assert_eq!(leaf_index, 100_000);
    assert_eq!(repo_leaf_indices.len(), 30);
    let build_elapsed = build_started.elapsed();

    let scanner = WorkspaceScanner::new(ScanConfig::default());
    let scan_started = Instant::now();
    let report = scanner.scan(&ws.root).unwrap();
    let scan_elapsed = scan_started.elapsed();

    println!(
        "bench_100k: created {leaf_index} leaf dirs + {} container dirs + 30 repos in {:.3}s; scan {:.3}s; dirs_scanned={}; repos={}",
        top_count + top_count * mid_count,
        build_elapsed.as_secs_f64(),
        scan_elapsed.as_secs_f64(),
        report.stats.dirs_scanned,
        report.repos.len(),
    );
    assert_eq!(report.repos.len(), 30);
    assert_eq!(report.stats.io_errors, 0);
    assert!(report.repos.iter().all(|repo| repo.name.starts_with('l')));
    assert!(
        report
            .repos
            .iter()
            .all(|repo| !same_path(&repo.path, &ws.root))
    );
    assert!(
        scan_elapsed.as_secs_f64() < 5.0,
        "100k scan took {:.3}s (budget < 5s)",
        scan_elapsed.as_secs_f64()
    );
}
