//! >10k 行真实文件正确性：12,000 行、多作者多次提交，验证逐行归属与范围查询。

mod common;

use blame::{BlameOptions, blame_file};
use common::TestRepo;

const LINES: usize = 12_000;
const BASE_TS: i64 = 1_700_000_000;

fn line_text(index: usize) -> String {
    format!("line {index:05} {}", "x".repeat(30))
}

fn build_lines() -> Vec<String> {
    (1..=LINES).map(line_text).collect()
}

#[test]
fn twelve_thousand_line_file_attributes_all_lines() {
    let repo = TestRepo::new();
    let mut lines = build_lines();
    let c1 = repo.commit(
        ("Alice Zhang", "alice@example.com"),
        BASE_TS,
        "feat: add 12k line file",
        &[("big.txt", Some(&(lines.join("\n") + "\n")))],
    );

    // Bob 修改三行（1-based: 100, 2500, 12000）。
    let bob_lines = [100usize, 2500, 12_000];
    for index in bob_lines {
        lines[index - 1] = format!("bob line {index:05}");
    }
    let c2 = repo.commit(
        ("Bob Stone", "bob@example.com"),
        BASE_TS + 60,
        "fix: touch three lines",
        &[("big.txt", Some(&(lines.join("\n") + "\n")))],
    );

    // Carol 修改一行。
    lines[5999] = "carol line 06000".to_owned();
    let c3 = repo.commit(
        ("Carol Diaz", "carol@example.com"),
        BASE_TS + 120,
        "feat: touch line 6000",
        &[("big.txt", Some(&(lines.join("\n") + "\n")))],
    );

    let result = blame_file(repo.path(), "big.txt", &BlameOptions::default()).expect("blame 12k");
    assert_eq!(result.len(), LINES);
    assert_eq!(result.lines.len(), LINES);
    assert_eq!(result.commits.len(), 3);
    for (index, line) in result.lines.iter().enumerate() {
        let expected_final = index + 1;
        assert_eq!(line.final_line as usize, expected_final);
        assert_eq!(line.content, lines[index]);
        if bob_lines.contains(&expected_final) {
            assert_eq!(line.oid, c2, "line {expected_final}");
            assert_eq!(line.author, "Bob Stone");
            assert_eq!(line.author_time, BASE_TS + 60);
            assert_eq!(line.summary, "fix: touch three lines");
        } else if expected_final == 6000 {
            assert_eq!(line.oid, c3, "line {expected_final}");
            assert_eq!(line.author, "Carol Diaz");
            assert_eq!(line.author_time, BASE_TS + 120);
            assert_eq!(line.summary, "feat: touch line 6000");
        } else {
            assert_eq!(line.oid, c1, "line {expected_final}");
            assert_eq!(line.author, "Alice Zhang");
            assert_eq!(line.author_time, BASE_TS);
            assert_eq!(line.summary, "feat: add 12k line file");
        }
    }

    let scoped = blame_file(
        repo.path(),
        "big.txt",
        &BlameOptions::new().line_range(99, 101),
    )
    .expect("range 12k");
    assert_eq!(scoped.len(), 3);
    assert_eq!(
        scoped
            .lines
            .iter()
            .map(|line| line.final_line)
            .collect::<Vec<_>>(),
        vec![99, 100, 101]
    );
    assert_eq!(scoped.lines[1].oid, c2);
    assert_eq!(scoped.lines[1].content, "bob line 00100");
}
