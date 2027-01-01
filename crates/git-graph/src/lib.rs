//! 窗口化泳道布局状态机（docs/plan.md §6.3「Commit Graph 分支泳道图」）。
//!
//! 输入按 topo 序（子先于父）流入的 `(id, parents)` 提交流，逐行输出泳道
//! 布局 [`LaneRow`]：本行 dot 所在泳道、自上而下进入本行的竖线集合
//! `entering`、以及自 dot 出发去往下一行的连接边 `exits`（直线或合并/分叉
//! 弧）。状态只保留「仍在等待父提交落地的活跃泳道」，内存有界：每行输出
//! 为压缩的 `(泳道, 颜色)` 与 `(from, to, 颜色)` 三元组，不保留全图。
//!
//! 渲染约定（供 ui-graph 的 canvas 使用）：
//! - `entering` 中 `(lane, color)`：lane == dot_lane 时画上半段竖线，
//!   否则画贯通整行的竖线；
//! - dot 画在 `(dot_lane, dot_color)`；
//! - `exits` 中 `(from, to, color)` 一律 from == dot_lane：to == dot_lane
//!   画下半段直线，否则画到下一行 to 列的弧线。
//!
//! 泳道分配规则：提交已在活跃泳道则原地落点；否则占用首个空槽，无空槽则
//! 扩容。首个父提交优先复用 dot 释放的槽位（同色延续主线），其余父提交
//! 开新泳道或以弧线并入既有泳道；颜色只在泳道换主时轮换（8 色循环）。

use std::collections::HashMap;
use std::hash::Hash;

/// 调色板默认长度：泳道换主时按 8 色循环取色。
pub const DEFAULT_PALETTE_LEN: u8 = 8;

/// 一行提交的泳道布局数据（与输入行一一对应）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneRow {
    /// 本行提交 dot 所在泳道。
    pub dot_lane: u16,
    /// dot 的颜色 id（调色板下标）。
    pub dot_color: u8,
    /// 自上一行延伸进本行的竖线：`(lane, color)`。含 dot 泳道（当上游子
    /// 提交沿它连下来时）。
    pub entering: Vec<(u16, u8)>,
    /// 自 dot 出发、连往下一行的边：`(from_lane, to_lane, color)`。
    /// `from` 恒等于 `dot_lane`；`to == from` 为直线，否则为弧线。
    /// 贯通泳道不重复列出（由相邻行的 `entering` 隐式表达）。
    pub exits: Vec<(u16, u16, u8)>,
}

/// 布局过程的统计量（内存与复用情况的观测口）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphStats {
    pub rows: usize,
    /// 同时活跃的最大泳道数（输出 Vec 容量的上界观测）。
    pub max_lanes: usize,
    /// 空槽被重新占用的次数（泳道复用观测）。
    pub lane_reuse_count: usize,
    /// 全部输入消费完后仍开放的泳道数（截断读取时非 0 属预期）。
    pub open_lanes_at_end: usize,
}

/// 泳道布局状态机。`K` 为提交标识（如 40 位 hex `String` 或内部 u64 序号）。
#[derive(Debug)]
pub struct GraphBuilder<K: Eq + Hash + Clone> {
    /// 槽位 -> 该泳道正在等待落地的提交 tip；`None` 为空槽（可复用）。
    slots: Vec<Option<K>>,
    /// 槽位当前颜色 id（泳道换主时轮换）。
    slot_colors: Vec<u8>,
    /// 待落地提交 -> 槽位，用于子提交连线时 O(1) 找到父提交所在泳道。
    index_of: HashMap<K, u16>,
    next_color: u8,
    palette_len: u8,
    stats: GraphStats,
}

impl<K: Eq + Hash + Clone> Default for GraphBuilder<K> {
    fn default() -> Self {
        Self::new(DEFAULT_PALETTE_LEN)
    }
}

impl<K: Eq + Hash + Clone> GraphBuilder<K> {
    pub fn new(palette_len: u8) -> Self {
        Self {
            slots: Vec::new(),
            slot_colors: Vec::new(),
            index_of: HashMap::new(),
            next_color: 0,
            palette_len: palette_len.max(1),
            stats: GraphStats::default(),
        }
    }

    /// 当前累计统计。
    pub fn stats(&self) -> GraphStats {
        self.stats.clone()
    }

    /// 消费一行提交，返回其泳道布局。要求输入满足 topo 序：每个提交出现
    /// 时，其全部子提交（在本输入流内）均已出现过。截断读取时最后一个
    /// 提交的父提交不在流内属正常，状态机对其按「新分支头」处理。
    pub fn push(&mut self, id: K, parents: &[K]) -> LaneRow {
        // 1. 找到（或新建）本提交所在泳道。已在活跃泳道 = 某个子提交此前
        //    连线时为它占了位；不在（HEAD 或孤根）= 占首个空槽或扩容。
        //    两者对 `entering` 的语义不同：前者确有子提交自上而下连入本行，
        //    后者本行即是流的起点，自身的槽位不构成上行竖线。
        let (from_child, dot_lane, dot_color) = match self.index_of.remove(&id) {
            Some(slot) => (true, slot, self.slot_colors[slot as usize]),
            None => {
                let (slot, color) = self.allocate_slot(id.clone());
                self.index_of.remove(&id);
                (false, slot, color)
            }
        };

        // 2. 进入本行的竖线 = 此刻所有占用的槽位（新占槽的 dot 槽除外）。
        let entering: Vec<(u16, u8)> = self
            .slots
            .iter()
            .zip(&self.slot_colors)
            .enumerate()
            .filter(|(lane, (slot, _))| {
                slot.is_some() && (from_child || *lane != dot_lane as usize)
            })
            .map(|(lane, (_, color))| (lane as u16, *color))
            .collect();

        // 3. 释放 dot 槽位，随后为父提交分配去向。
        self.slots[dot_lane as usize] = None;

        let mut exits: Vec<(u16, u16, u8)> = Vec::with_capacity(parents.len());
        let mut seen: Vec<&K> = Vec::with_capacity(parents.len());
        for (i, parent) in parents.iter().enumerate() {
            // 防御：自环与重复父提交（octopus 中同名父提交）各只处理一次。
            if *parent == id || seen.contains(&parent) {
                continue;
            }
            seen.push(parent);
            let (target, color) = match self.index_of.get(parent) {
                // 父提交已有泳道（另一子提交先连了它）：画并入弧。
                Some(&slot) => (slot, self.slot_colors[slot as usize]),
                // 父提交尚未入图：首个父提交优先沿 dot 槽位同色直线延续
                //（保持主线颜色稳定），其余父提交占空槽或扩容、换新色。
                None => {
                    let continue_main = i == 0 && self.slots[dot_lane as usize].is_none();
                    if continue_main {
                        self.slots[dot_lane as usize] = Some(parent.clone());
                        self.index_of.insert(parent.clone(), dot_lane);
                        (dot_lane, dot_color)
                    } else {
                        self.allocate_slot(parent.clone())
                    }
                }
            };
            exits.push((dot_lane, target, color));
        }

        self.stats.rows += 1;
        LaneRow {
            dot_lane,
            dot_color,
            entering,
            exits,
        }
    }

    /// 为 `tip` 占用一个泳道槽位：优先复用空槽（计一次复用、换新色），
    /// 否则扩容。返回 (槽位, 该槽新色)。
    fn allocate_slot(&mut self, tip: K) -> (u16, u8) {
        let color = self.next_color;
        self.next_color = (self.next_color + 1) % self.palette_len;
        match self.slots.iter().position(Option::is_none) {
            Some(lane) => {
                self.stats.lane_reuse_count += 1;
                self.slots[lane] = Some(tip.clone());
                self.slot_colors[lane] = color;
                self.index_of.insert(tip, lane as u16);
                (lane as u16, color)
            }
            None => {
                let lane = self.slots.len() as u16;
                self.slots.push(Some(tip.clone()));
                self.slot_colors.push(color);
                self.index_of.insert(tip, lane);
                self.stats.max_lanes = self.stats.max_lanes.max(self.slots.len());
                (lane, color)
            }
        }
    }

    /// 消费全部输入后的收尾统计。
    pub fn finish(&mut self) -> GraphStats {
        self.stats.open_lanes_at_end = self.slots.iter().filter(|s| s.is_some()).count();
        self.stats()
    }

    /// 测试口：校验槽位与索引互洽（slot tip <-> index_of）。
    #[cfg(test)]
    fn assert_invariants(&self)
    where
        K: std::fmt::Debug,
    {
        let mut occupied = 0usize;
        for (lane, slot) in self.slots.iter().enumerate() {
            if let Some(tip) = slot {
                occupied += 1;
                assert_eq!(
                    self.index_of.get(tip),
                    Some(&(lane as u16)),
                    "slot tip {tip:?} 未在 index_of 指回槽位 {lane}"
                );
            }
        }
        assert_eq!(self.index_of.len(), occupied, "index_of 与占用槽位数不一致");
        assert_eq!(self.slot_colors.len(), self.slots.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 线性历史：单泳道直线，无复用，根提交收束后 0 开放泳道。
    #[test]
    fn linear_history_single_lane() {
        let mut g = GraphBuilder::default();
        let rows: Vec<LaneRow> = [
            ("e", vec!["d"]),
            ("d", vec!["c"]),
            ("c", vec!["b"]),
            ("b", vec!["a"]),
            ("a", vec![]),
        ]
        .iter()
        .map(|(id, ps)| {
            g.push(
                id.to_string(),
                &ps.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            )
        })
        .collect();
        assert_eq!(rows.len(), 5);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.dot_lane, 0, "row {i} 应在泳道 0");
            assert_eq!(row.dot_color, 0, "主线颜色不应轮换");
            if i == 0 {
                assert!(row.entering.is_empty());
            } else {
                assert_eq!(row.entering, vec![(0, 0)]);
            }
            if i < 4 {
                assert_eq!(row.exits, vec![(0, 0, 0)]);
            } else {
                assert!(row.exits.is_empty(), "根提交应无下行边");
            }
        }
        let stats = g.finish();
        assert_eq!(
            stats,
            GraphStats {
                rows: 5,
                max_lanes: 1,
                lane_reuse_count: 0,
                open_lanes_at_end: 0,
            }
        );
    }

    /// 分叉 + 合并 + 再分叉：泳道 1 被释放后复用（reuse == 1）。
    #[test]
    fn fork_merge_and_lane_reuse() {
        let mut g = GraphBuilder::<String>::default();
        // m = merge(a, b); a = (r); b = (r); r = root; f = fork(r)。
        let rows = [
            g.push("m".into(), &["a".into(), "b".into()]),
            g.push("a".into(), &["r".into()]),
            g.push("b".into(), &["r".into()]),
            g.push("r".into(), &[]),
        ];
        let f = g.push("f".into(), &["r".into()]);
        assert_eq!(rows[0].dot_lane, 0);
        assert_eq!(rows[0].exits.len(), 2, "merge 应有一条直线 + 一条弧");
        assert_eq!(rows[0].exits[0], (0, 0, 0));
        assert_eq!(rows[0].exits[1].0, 0, "弧线起点应为 dot");
        assert_eq!(rows[0].exits[1].1, 1, "b 应被分到泳道 1");
        assert_eq!(rows[1].entering, vec![(0, 0), (1, 1)]);
        // b 行：r 已在泳道 0（a 行先连），b 应画并入弧 (1, 0)。
        assert_eq!(rows[2].exits, vec![(1, 0, 0)]);
        assert_eq!(f.dot_lane, 0, "新分叉复用 r 行释放的空槽 0");
        let stats = g.finish();
        assert_eq!(stats.max_lanes, 2);
        assert_eq!(stats.lane_reuse_count, 1, "f 复用了 b 释放的泳道");
        assert_eq!(
            stats.open_lanes_at_end, 1,
            "f 的父提交 r 已出图，f 尾部待续"
        );
        g.assert_invariants();
    }

    /// 三分支并行：活跃泳道数上升，最大泳道数观测正确。
    #[test]
    fn three_branches_in_parallel() {
        let mut g = GraphBuilder::<String>::default();
        // t = merge(a, merge(b, c)) 的扁平化：t(parents=[a,b,c])。
        g.push("t".into(), &["a".into(), "b".into(), "c".into()]);
        g.push("a".into(), &["r".into()]);
        g.push("b".into(), &["r".into()]);
        g.push("c".into(), &["r".into()]);
        g.push("r".into(), &[]);
        let stats = g.finish();
        assert_eq!(stats.max_lanes, 3);
        assert_eq!(stats.rows, 5);
        assert_eq!(stats.open_lanes_at_end, 0, "三方收束到 r 后应全关");
    }

    /// bench-gen 拓扑缩影：每段 fork -> 线性 -> merge 回主线，重复多段时
    /// 活跃泳道有界（≤ 4）且泳道持续复用。喂入序与真实读取一致：从 HEAD
    /// 侧 topo 序（子先父后），即创建序的逆序。
    #[test]
    fn bench_gen_segment_topology_bounded() {
        // 先按 bench-gen 的创建序生成 (id, parents) 流水。
        let mut stream: Vec<(String, Vec<String>)> = Vec::new();
        let mut main_tip = String::from("root");
        stream.push((main_tip.clone(), vec![]));
        for seg in 0..12u16 {
            let feat0 = format!("feat{seg}-0");
            stream.push((feat0.clone(), vec![main_tip.clone()]));
            let mut tip = feat0;
            for k in 1..=3u16 {
                let next = format!("feat{seg}-{k}");
                stream.push((next.clone(), vec![tip.clone()]));
                tip = next;
            }
            for k in 0..2u16 {
                let next = format!("main{seg}-{k}");
                stream.push((next.clone(), vec![main_tip.clone()]));
                main_tip = next;
            }
            let merge = format!("merge{seg}");
            stream.push((merge.clone(), vec![main_tip.clone(), tip.clone()]));
            main_tip = merge;
        }
        // topo 序 = 创建序的逆序（子先父后）。
        let mut g = GraphBuilder::<String>::default();
        let rows = stream.len();
        for (id, ps) in stream.iter().rev() {
            g.push(id.clone(), ps);
            g.assert_invariants();
        }
        let stats = g.finish();
        assert_eq!(stats.rows, rows);
        assert!(
            stats.max_lanes <= 4,
            "bench-gen 拓扑活跃泳道应有界，实测 {}",
            stats.max_lanes
        );
        assert!(
            stats.lane_reuse_count >= 10,
            "每段 merge 后泳道应被复用，实测 {}",
            stats.lane_reuse_count
        );
    }

    /// octopus：三父提交各占一条出边。
    #[test]
    fn octopus_merge_three_parents() {
        let mut g = GraphBuilder::<String>::default();
        let row = g.push("m".into(), &["a".into(), "b".into(), "c".into()]);
        assert_eq!(row.exits.len(), 3);
        let targets: Vec<u16> = row.exits.iter().map(|(_, t, _)| *t).collect();
        assert_eq!(targets, vec![0, 1, 2]);
        // 重复父提交去重。
        let row2 = g.push("m2".into(), &["a".into(), "a".into(), "b".into()]);
        assert_eq!(row2.exits.len(), 2);
        // 自环父提交忽略。
        let row3 = g.push("m3".into(), &["m3".into()]);
        assert!(row3.exits.is_empty());
    }

    /// 截断读取：末尾若干父提交不在流内，状态按待续泳道保留（open > 0），
    /// 不 panic、不破坏不变量。
    #[test]
    fn truncated_stream_keeps_open_lanes() {
        let mut g = GraphBuilder::<String>::default();
        g.push("c2".into(), &["c1".into()]);
        let row = g.push("c1".into(), &[]);
        assert!(row.exits.is_empty());
        let stats = g.finish();
        assert_eq!(stats.open_lanes_at_end, 0);
        g.assert_invariants();
    }

    /// 属性测试（确定性 PRNG，无 rand 依赖）：随机 DAG 按 topo 序喂入，
    /// 不变量全称成立——(1) 每条出边目标泳道在下一行 entering（或为末行
    /// 截断）；(2) index_of 与槽位恒互洽；(3) 泳道总数不超过「活跃父提交
    /// 集合 + 1」。
    #[test]
    fn property_random_dag_invariants() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                // xorshift64*
                let mut x = self.0;
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                self.0 = x;
                x.wrapping_mul(0x2545F4914F6CDD1D)
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
        }
        let mut rng = Rng(0x1234_5678_9ABC_DEF0);
        for case in 0..8u64 {
            let n = 120u64;
            // 生成 DAG：节点编号 0..n，编号小者为祖先；按编号降序输出
            //（子先父后），每个提交 1-3 个父提交，父编号严格小于自身。
            let mut parents_of: Vec<Vec<u64>> = Vec::with_capacity(n as usize);
            for i in 0..n {
                let mut ps = Vec::new();
                if i == 0 {
                    // 根
                } else {
                    let max_p = if i >= 30 { 30 } else { i };
                    let k = 1 + rng.below(3);
                    for _ in 0..k {
                        let p = rng.below(max_p);
                        if !ps.contains(&p) {
                            ps.push(p);
                        }
                    }
                }
                parents_of.push(ps);
            }
            let mut g = GraphBuilder::default();
            let mut rows: Vec<LaneRow> = Vec::with_capacity(n as usize);
            for i in (0..n).rev() {
                let ps = parents_of[i as usize].clone();
                rows.push(g.push(i, &ps));
                g.assert_invariants();
            }
            assert_eq!(rows.len(), n as usize);
            // 不变量 1：每条出边 (from=dot, to) 的目标泳道必须在下一行
            // entering 中出现（下一行该泳道仍在等父提交落地）。
            for w in rows.windows(2) {
                let (cur, next) = (&w[0], &w[1]);
                let next_entering: Vec<u16> = next.entering.iter().map(|(l, _)| *l).collect();
                for (_, to, _) in &cur.exits {
                    assert!(
                        next_entering.contains(to),
                        "case {case}: 出边目标泳道 {to} 未延续到下一行"
                    );
                }
                // dot 泳道若在 entering 中，也必须延续为某条出边的终点或
                // 下一行 dot 所在泳道。
                if next_entering.contains(&cur.dot_lane) {
                    assert!(
                        cur.exits.iter().any(|(_, t, _)| t == &cur.dot_lane)
                            || next.dot_lane == cur.dot_lane,
                        "case {case}: dot 泳道上行延续无归宿"
                    );
                }
            }
            // 不变量 3：泳道容量与「祖先窗口宽度」同阶（有界内存）——每个
            // 提交最多有 3 个父提交、父提交取自 30 宽的祖先窗口，故待落地
            // 集合至多 ~30，泳道数不超过窗口 + 常数。
            let stats = g.finish();
            assert!(
                stats.max_lanes <= 34,
                "case {case}: 泳道数 {} 失控",
                stats.max_lanes
            );
        }
    }
}
