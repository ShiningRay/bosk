//! 合成 patch 样本生成器（2k / 50k 行）。
//!
//! 规则（docs/plan.md §7 Day 3–5 切片 2）：patch 里包含中文注释、长行
//! （最多 ~3 KB）与 CJK 混排；不往仓库塞巨大的静态 patch 文件，
//! 样本全部程序化生成（同 seed 完全可复现），超大样本按需生成。

/// 简易确定性 LCG（同 seed 完全复现，跨平台一致）。
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Lcg(seed | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

/// 生成一个目标约 `target_patch_lines` 行的 unified patch 文本。
/// 返回 (patch 文本, 实际 patch 行数)。
pub fn generate_patch(target_patch_lines: usize, seed: u64) -> (String, usize) {
    let mut rng = Lcg::new(seed);
    let mut out = String::with_capacity(target_patch_lines * 64);
    out.push_str("diff --git a/src/generated_sample.rs b/src/generated_sample.rs\n");
    out.push_str("index a1b2c3d..e4f5a6b 100644\n");
    out.push_str("--- a/src/generated_sample.rs\n");
    out.push_str("+++ b/src/generated_sample.rs\n");

    let mut old_line: u32 = 1;
    let mut new_line: u32 = 1;
    let mut patch_lines = 0usize;
    let mut hunk_no = 0usize;

    while patch_lines < target_patch_lines {
        let remaining = target_patch_lines - patch_lines;
        let hunk_budget = remaining.min(rng.range(30, 90) as usize);
        let header_start_old = old_line;
        let header_start_new = new_line;
        let mut body = String::new();
        let mut old_count: u32 = 0;
        let mut new_count: u32 = 0;
        let mut body_lines = 0usize;

        // 每个 hunk：上下文 + 一段「删/增混合」+ 上下文；预算内循环。
        let mut phase_change_done = false;
        while body_lines + 8 < hunk_budget || !phase_change_done {
            // 前导上下文 2-4 行。
            let lead = rng.range(2, 4) as usize;
            for _ in 0..lead {
                if body_lines + 8 >= hunk_budget && phase_change_done {
                    break;
                }
                body.push_str(&context_line(old_line, new_line, &mut rng));
                old_line += 1;
                new_line += 1;
                old_count += 1;
                new_count += 1;
                body_lines += 1;
            }
            // 变更段：k1 删 + k2 增（中文注释 / 长行 / CJK 混排）。
            if !phase_change_done {
                let k_del = rng.range(1, 8) as usize;
                let k_add = rng.range(1, 8) as usize;
                let long_every = rng.range(3, 9) as usize;
                for i in 0..k_del {
                    body.push_str(&format!(
                        "-fn removed_{hunk_no}_{i}(x: u32) -> u32 {{ x * {i} + {} }}\n",
                        old_line
                    ));
                    old_line += 1;
                    old_count += 1;
                    body_lines += 1;
                }
                for i in 0..k_add {
                    let is_long = i % long_every.max(1) == long_every.max(1) - 1;
                    let content = if is_long {
                        long_line(&mut rng)
                    } else {
                        format!(
                            "// 新增注释 {hunk_no}/{i}：中文内容——CJK 混排与「标点」；fn added_{hunk_no}_{i}() {{ {} }}",
                            new_line
                        )
                    };
                    body.push('+');
                    body.push_str(&content);
                    body.push('\n');
                    new_line += 1;
                    new_count += 1;
                    body_lines += 1;
                }
                phase_change_done = true;
            }
            // 尾随上下文 2-4 行。
            let trail = rng.range(2, 4) as usize;
            for _ in 0..trail {
                if body_lines + 4 >= hunk_budget {
                    break;
                }
                body.push_str(&context_line(old_line, new_line, &mut rng));
                old_line += 1;
                new_line += 1;
                old_count += 1;
                new_count += 1;
                body_lines += 1;
            }
            if body_lines + 8 >= hunk_budget {
                break;
            }
        }

        // hunk 头（git 风格：count == 1 可省略，这里统一显式带 count）。
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@ fn region_{}()\n",
            header_start_old, old_count, header_start_new, new_count, hunk_no
        ));
        out.push_str(&body);
        patch_lines += body_lines + 1; // + hunk 头

        // hunk 间跳过未变更行。
        let gap = rng.range(20, 200) as u32;
        old_line += gap;
        new_line += gap;
        hunk_no += 1;
    }

    (out, patch_lines)
}

fn context_line(old_line: u32, new_line: u32, rng: &mut Lcg) -> String {
    if rng.next() % 2 == 0 {
        format!(
            "    // 上下文 {old_line}/{new_line}：中文注释行（示例样例样本）\n"
        )
    } else {
        format!(
            "    let context_{old_line}_{new_line} = compute({}, {}); // context line\n",
            old_line, new_line
        )
    }
}

/// ~0.5-3 KB 的超长行（ASCII + CJK 混排）。
fn long_line(rng: &mut Lcg) -> String {
    let len = rng.range(500, 3000) as usize;
    let mut s = String::with_capacity(len * 3);
    s.push_str("// 长行：");
    while s.len() < len {
        s.push_str(&format!(
            "字段{}=「中文值-{}」，",
            s.len(),
            rng.next() % 100_000
        ));
    }
    s.push_str(" // end-of-long-line");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_patch_is_parseable_and_reproducible() {
        let (a, n_a) = generate_patch(500, 42);
        let (b, _n_b) = generate_patch(500, 42);
        assert_eq!(a, b, "same seed must reproduce");
        assert!(
            (450..=550).contains(&n_a),
            "patch lines ~target: {n_a}"
        );
        let files = diff_core::parse_patch(&a).expect("patch must parse");
        assert_eq!(files.len(), 1);
        assert!(files[0].hunks.len() > 3, "multiple hunks expected");
        // 内容包含中文与超长行。
        assert!(a.contains("中文内容"));
        assert!(a.lines().any(|l| l.len() > 1000), "long line expected");
        let (big, n_big) = generate_patch(50_000, 7);
        assert!(n_big >= 49_000);
        let files = diff_core::parse_patch(&big).expect("big patch must parse");
        assert!(files[0].hunks.len() > 500);
    }
}
