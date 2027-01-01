//! Deterministic file content, including Chinese-text files, so generated
//! fixtures exercise non-ASCII handling in diff/status/encoding code paths.

use crate::rng::Rng;

const ZH_SENTENCES: &[&str] = &[
    "这是一段用于性能基准测试的中文文本，覆盖常用汉字与全角标点。",
    "Bosk 是一款面向多仓库场景的高性能 Git 客户端，需要同时处理海量提交与庞大工作区。",
    "基准数据必须可复现，生成器以固定随机种子驱动全部文件内容与拓扑结构。",
    "分支在日常开发中频繁分叉与合并，合成历史应当接近真实团队的协作节奏。",
    "状态扫描与差异计算是客户端最高频的两类操作，也是本次基准的重点。",
    "中文内容文件用于检验编码转换、换行处理与差异比对的正确性。",
    "提交历史按固定节奏推进，大约每五十次提交执行一次分支合并。",
    "工作区中保留大量已修改与未跟踪文件，用于模拟真实的开发现场。",
    "生成器只依赖 git 命令行子进程，不引入任何额外的运行时依赖。",
    "全部数据存放于仓库之外的目标目录，避免污染源代码工作区。",
];

const EN_SENTENCES: &[&str] = &[
    "scan the worktree and refresh the status cache incrementally",
    "compute the diff against the merge base of the current branch",
    "walk the commit graph lazily, reusing previously loaded segments",
    "resolve merge bases with a bitmap-aware priority queue",
    "stream pack data directly into the object store on import",
    "coalesce adjacent hunks before rendering the diff view",
    "batch ref updates to avoid one syscall per reference",
    "keep blame annotations warm across successive queries",
];

/// Build one deterministic file body. `seq` (commit index or file index) is
/// baked into the content so two generations of the same path always differ.
pub fn blob(seq: u64, path: &str, rng: &mut Rng, chinese: bool, state: Option<&str>) -> Vec<u8> {
    let mut s = String::new();
    s.push_str(&format!("file: {path}\n"));
    if let Some(st) = state {
        s.push_str(&format!("state: {st}\n"));
    }
    s.push_str(&format!("sequence: {seq}\n"));
    s.push_str("generator: bench-gen (bosk phase 0 fixtures)\n\n");

    let lines = 6 + rng.below(12);
    for _ in 0..lines {
        if chinese {
            let i = rng.below(ZH_SENTENCES.len() as u64) as usize;
            s.push_str(ZH_SENTENCES[i]);
        } else {
            let i = rng.below(EN_SENTENCES.len() as u64) as usize;
            s.push_str(EN_SENTENCES[i]);
        }
        s.push('\n');
    }
    if chinese {
        s.push_str(&format!("\n—— 第 {seq} 号内容，由 bench-gen 自动生成。\n"));
    }
    s.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_is_deterministic_and_differs_by_seq() {
        let mut a = Rng::new(1);
        let mut b = Rng::new(1);
        let x = blob(10, "p.txt", &mut a, true, None);
        let y = blob(10, "p.txt", &mut b, true, None);
        let z = blob(11, "p.txt", &mut b, true, None);
        assert_eq!(x, y);
        assert_ne!(x, z);
        let text = String::from_utf8(x).unwrap();
        assert!(text.contains("bench-gen 自动生成"));
    }
}
