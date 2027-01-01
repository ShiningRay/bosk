//! [`ChangeBatch`]：一个防抖窗口内全部事件的合并结果（issue #13 的三类
//! 独立槽位 + 有界去重路径集），以及「按路径查缓存失效」的
//! [`CacheInvalidator`] 辅助结构。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Instant;

use crate::classify::{ChangeClass, ClassifiedEvent};

/// 有界、去重的 worktree 变更路径集合（仓库相对路径，`/` 分隔）。
///
/// 超过上限后新路径被丢弃并置 `truncated`（丢弃数另计）——消费者看到
/// `truncated` 应按「全量刷新」处理，而不是假装集合完整。
#[derive(Debug, Clone)]
pub struct BoundedPathSet {
    max_paths: usize,
    /// 插入序保留，保证迭代顺序确定（测试与下游日志可复现）。
    paths: Vec<String>,
    seen: HashSet<String>,
    truncated: bool,
    dropped: u64,
}

impl BoundedPathSet {
    /// 上限为 0 的集合没有意义；调用方经 `WatchConfig` 校验保证 > 0。
    pub fn new(max_paths: usize) -> Self {
        debug_assert!(max_paths > 0, "max_paths must be > 0");
        Self {
            max_paths: max_paths.max(1),
            paths: Vec::new(),
            seen: HashSet::new(),
            truncated: false,
            dropped: 0,
        }
    }

    /// 插入路径；返回是否真正新增（重复路径合并不算新增）。
    /// 已满时置 `truncated`、计丢弃并返回 false。
    pub fn insert(&mut self, path: String) -> bool {
        if !self.seen.insert(path.clone()) {
            return false; // 窗口内重复事件：合并，不占新槽位。
        }
        if self.paths.len() >= self.max_paths {
            self.seen.remove(&path);
            self.truncated = true;
            self.dropped += 1;
            return false;
        }
        self.paths.push(path);
        true
    }

    /// 是否包含该相对路径。
    pub fn contains(&self, path: &str) -> bool {
        self.seen.contains(path)
    }

    /// 已保留路径数。
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// 路径集是否超界（有路径被丢弃）。
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// 被丢弃的新增路径总数。
    pub fn dropped_count(&self) -> u64 {
        self.dropped
    }

    /// 上限。
    pub fn max_paths(&self) -> usize {
        self.max_paths
    }

    /// 按插入序迭代（确定性）。
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.paths.iter().map(String::as_str)
    }
}

/// 一个防抖窗口的合并结果。三类信号彼此独立，可各自触发刷新。
#[derive(Debug, Clone)]
pub struct ChangeBatch {
    refs_changed: bool,
    index_changed: bool,
    worktree_changed: bool,
    paths: BoundedPathSet,
    raw_events: u64,
    first_event_at: Option<Instant>,
    flushed_at: Option<Instant>,
}

impl ChangeBatch {
    pub(crate) fn new(max_paths: usize) -> Self {
        Self {
            refs_changed: false,
            index_changed: false,
            worktree_changed: false,
            paths: BoundedPathSet::new(max_paths),
            raw_events: 0,
            first_event_at: None,
            flushed_at: None,
        }
    }

    /// 合并一条分类后的事件（worker 内部用）。
    pub(crate) fn ingest(&mut self, event: &ClassifiedEvent, now: Instant) {
        self.raw_events += 1;
        if self.first_event_at.is_none() {
            self.first_event_at = Some(now);
        }
        match event.class {
            ChangeClass::Refs => self.refs_changed = true,
            ChangeClass::Index => self.index_changed = true,
            ChangeClass::Worktree => {
                self.worktree_changed = true;
                if let Some(path) = &event.rel_path {
                    self.paths.insert(path.clone());
                }
                // rel_path 为 None：无法定位（极端后端行为）——保留
                // worktree_changed 信号，路径级失效退化为全量。
            }
            ChangeClass::Noise => {}
        }
    }

    /// 批次是否为空（没有任何一类变更，整批可丢）。
    pub fn is_empty(&self) -> bool {
        !(self.refs_changed || self.index_changed || self.worktree_changed)
    }

    /// 窗口内 HEAD/refs/packed-refs 等是否变化。
    pub fn refs_changed(&self) -> bool {
        self.refs_changed
    }

    /// 窗口内 `.git/index` 是否变化。
    pub fn index_changed(&self) -> bool {
        self.index_changed
    }

    /// 窗口内工作区是否有变化（即使路径不可定位）。
    pub fn worktree_changed(&self) -> bool {
        self.worktree_changed
    }

    /// worktree 变更路径集合（相对仓库根，去重、有界）。
    pub fn worktree_paths(&self) -> &BoundedPathSet {
        &self.paths
    }

    /// 窗口内接收到的原始 notify 事件条数（含重复与噪音）。
    pub fn raw_event_count(&self) -> u64 {
        self.raw_events
    }

    /// 路径集是否超界（需按全量刷新处理）。
    pub fn is_truncated(&self) -> bool {
        self.paths.is_truncated()
    }

    /// 窗口首条事件时间。
    pub fn first_event_at(&self) -> Option<Instant> {
        self.first_event_at
    }

    /// 批次交付时间（worker flush 时刻；间隔断言以此为准）。
    pub fn flushed_at(&self) -> Option<Instant> {
        self.flushed_at
    }

    pub(crate) fn mark_flushed(&mut self, now: Instant) {
        self.flushed_at = Some(now);
    }

    /// 该批是否影响给定的仓库相对路径。路径集超界时保守返回 true
    /// （索引类失效请改用 [`ChangeBatch::index_changed`] 与
    /// [`CacheDeps::index`] 组合）。
    pub fn affects_path(&self, rel_path: &str) -> bool {
        self.is_truncated() || self.paths.contains(rel_path)
    }
}

/// 一个缓存键对仓库状态的依赖描述。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheDeps {
    /// 依赖的 worktree 相对路径（`/` 分隔，须与批次路径同构）。
    pub paths: Vec<String>,
    /// 依赖 git index（status/暂存区视图类缓存置 true）。
    pub index: bool,
    /// 依赖 HEAD/refs（分支、历史图、ahead/behind 类缓存置 true）。
    pub refs: bool,
}

/// 按路径查缓存失效：登记每个键的 [`CacheDeps`]，`ChangeBatch` 到达后
/// 只返回受影响的键（status/diff 缓存只失效受影响路径，issue #13）。
///
/// `invalidate` 不清除登记（键登记一次、随批次反复判定）；键失效后由
/// 消费者自行重算并可选 [`CacheInvalidator::unregister`]。
#[derive(Debug)]
pub struct CacheInvalidator<K: Ord + Clone> {
    by_key: BTreeMap<K, CacheDeps>,
    /// BTree 有序结构保证失效结果的确定性（HashMap 迭代序随机）。
    by_path: BTreeMap<String, BTreeSet<K>>,
}

// derive(Default) 会把 K: Default 绑定强加进来（K 只是键，不需要 Default），
// 手写实现保持 K: Ord + Clone。
impl<K: Ord + Clone> Default for CacheInvalidator<K> {
    fn default() -> Self {
        Self {
            by_key: BTreeMap::new(),
            by_path: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Clone> CacheInvalidator<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记（或整体替换）一个键的依赖。
    pub fn register(&mut self, key: K, deps: CacheDeps) {
        if let Some(old) = self.by_key.insert(key.clone(), deps.clone()) {
            for path in &old.paths {
                if let Some(keys) = self.by_path.get_mut(path) {
                    keys.remove(&key);
                    if keys.is_empty() {
                        self.by_path.remove(path);
                    }
                }
            }
        }
        for path in &deps.paths {
            self.by_path
                .entry(path.clone())
                .or_default()
                .insert(key.clone());
        }
    }

    /// 注销一个键；返回此前是否登记过。
    pub fn unregister(&mut self, key: &K) -> bool {
        let Some(deps) = self.by_key.remove(key) else {
            return false;
        };
        for path in &deps.paths {
            if let Some(keys) = self.by_path.get_mut(path) {
                keys.remove(key);
                if keys.is_empty() {
                    self.by_path.remove(path);
                }
            }
        }
        true
    }

    /// 已登记键数。
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// 是否没有任何登记。
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// 返回本批受影响的键（有序、去重）。路径集超界的批次按全量处理。
    pub fn invalidate(&self, batch: &ChangeBatch) -> Vec<K> {
        if batch.is_truncated() {
            return self.by_key.keys().cloned().collect();
        }
        let mut hit: BTreeSet<K> = BTreeSet::new();
        if batch.refs_changed() {
            for (key, deps) in &self.by_key {
                if deps.refs {
                    hit.insert(key.clone());
                }
            }
        }
        if batch.index_changed() {
            for (key, deps) in &self.by_key {
                if deps.index {
                    hit.insert(key.clone());
                }
            }
        }
        for path in batch.worktree_paths().iter() {
            if let Some(keys) = self.by_path.get(path) {
                hit.extend(keys.iter().cloned());
            }
        }
        hit.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wt(path: &str) -> ClassifiedEvent {
        ClassifiedEvent {
            class: ChangeClass::Worktree,
            rel_path: Some(path.to_string()),
        }
    }

    fn cls(class: ChangeClass) -> ClassifiedEvent {
        ClassifiedEvent {
            class,
            rel_path: None,
        }
    }

    fn ingest(batch: &mut ChangeBatch, event: &ClassifiedEvent) {
        batch.ingest(event, Instant::now());
    }

    #[test]
    fn bounded_set_dedups_and_truncates() {
        let mut set = BoundedPathSet::new(2);
        assert!(set.insert("a".into()));
        assert!(!set.insert("a".into()), "dup path merges, not new slot");
        assert_eq!(set.len(), 1);
        assert!(set.insert("b".into()));
        assert!(!set.insert("c".into()));
        assert!(set.is_truncated());
        assert_eq!(set.dropped_count(), 1);
        assert!(set.contains("a") && set.contains("b") && !set.contains("c"));
        let collected: Vec<&str> = set.iter().collect();
        assert_eq!(collected, ["a", "b"], "insertion order is deterministic");
    }

    #[test]
    fn batch_merges_classes_and_paths() {
        let mut batch = ChangeBatch::new(8);
        ingest(&mut batch, &wt("src/a.rs"));
        ingest(&mut batch, &wt("src/a.rs")); // dup
        ingest(&mut batch, &cls(ChangeClass::Refs));
        ingest(&mut batch, &cls(ChangeClass::Index));
        ingest(&mut batch, &cls(ChangeClass::Noise));
        assert!(batch.refs_changed() && batch.index_changed() && batch.worktree_changed());
        assert_eq!(batch.raw_event_count(), 5);
        assert!(!batch.is_truncated());
        assert_eq!(batch.worktree_paths().len(), 1);
        assert!(batch.affects_path("src/a.rs"));
        assert!(!batch.affects_path("src/other.rs"));
    }

    #[test]
    fn empty_and_truncated_batches() {
        let mut noise_only = ChangeBatch::new(8);
        ingest(&mut noise_only, &cls(ChangeClass::Noise));
        assert!(noise_only.is_empty(), "noise-only batch is droppable");

        let mut truncated = ChangeBatch::new(1);
        ingest(&mut truncated, &wt("a"));
        ingest(&mut truncated, &wt("b"));
        assert!(truncated.is_truncated());
        assert!(
            truncated.affects_path("anything"),
            "truncated is conservative"
        );
    }

    #[test]
    fn invalidator_only_invalidates_affected_keys() {
        let mut inv: CacheInvalidator<u32> = CacheInvalidator::new();
        inv.register(
            1,
            CacheDeps {
                paths: vec!["src/a.rs".into()],
                ..Default::default()
            },
        );
        inv.register(
            2,
            CacheDeps {
                index: true,
                ..Default::default()
            },
        );
        inv.register(
            3,
            CacheDeps {
                refs: true,
                ..Default::default()
            },
        );
        inv.register(
            4,
            CacheDeps {
                paths: vec!["src/a.rs".into(), "src/b.rs".into()],
                ..Default::default()
            },
        );
        assert_eq!(inv.len(), 4);

        let mut worktree_a = ChangeBatch::new(8);
        ingest(&mut worktree_a, &wt("src/a.rs"));
        assert_eq!(inv.invalidate(&worktree_a), vec![1, 4]);

        let mut index_batch = ChangeBatch::new(8);
        ingest(&mut index_batch, &cls(ChangeClass::Index));
        assert_eq!(inv.invalidate(&index_batch), vec![2]);

        let mut refs_batch = ChangeBatch::new(8);
        ingest(&mut refs_batch, &cls(ChangeClass::Refs));
        assert_eq!(inv.invalidate(&refs_batch), vec![3]);

        let empty = ChangeBatch::new(8);
        assert!(inv.invalidate(&empty).is_empty());

        let mut truncated = ChangeBatch::new(1);
        ingest(&mut truncated, &wt("x"));
        ingest(&mut truncated, &wt("y"));
        assert_eq!(
            inv.invalidate(&truncated),
            vec![1, 2, 3, 4],
            "truncated = full"
        );
    }

    #[test]
    fn invalidator_register_replaces_old_deps() {
        let mut inv: CacheInvalidator<u32> = CacheInvalidator::new();
        inv.register(
            1,
            CacheDeps {
                paths: vec!["old.txt".into()],
                ..Default::default()
            },
        );
        inv.register(
            1,
            CacheDeps {
                paths: vec!["new.txt".into()],
                ..Default::default()
            },
        );

        let mut batch_old = ChangeBatch::new(8);
        ingest(&mut batch_old, &wt("old.txt"));
        assert!(inv.invalidate(&batch_old).is_empty(), "stale dep removed");

        let mut batch_new = ChangeBatch::new(8);
        ingest(&mut batch_new, &wt("new.txt"));
        assert_eq!(inv.invalidate(&batch_new), vec![1]);

        assert!(inv.unregister(&1));
        assert!(!inv.unregister(&1), "unregister is idempotent");
        assert!(inv.is_empty());
    }
}
