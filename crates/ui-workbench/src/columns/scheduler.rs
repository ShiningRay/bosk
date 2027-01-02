//! 三档 watcher 调度（issue #50 性能预算，docs/plan.md §10.1）：
//! - **焦点列**：实时事件，每次事件立即刷新（watcher 自身 800ms 防抖）；
//! - **可见列**：慢轮询，默认 [`VISIBLE_POLL_INTERVAL`]（≥2s），期间多个
//!   请求合并为一次（防抖合并），每列两次刷新间隔不小于最小间隔；
//! - **隐藏列**（折叠 / 超出 6 列上限）：不轮询、不监听，请求只标记
//!   `needs_refresh_on_show`；切回可见/焦点时恰好刷新一次。
//!
//! 时间 `now` 全部由调用方注入（可确定性测试，不 sleep）。调度器只输出
//! 决策（[`RefreshRequest`]），不直接做 IO。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::columns::model::{ColumnModel, ColumnTier, VISIBLE_POLL_INTERVAL, path_key};

/// 刷新原因（调用方按原因决定记录/触发哪类加载）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshReason {
    /// 列首次/切换成为焦点：立即刷新一次轻量状态并启动重加载。
    FocusSwitch,
    /// 焦点列实时 watcher 事件。
    FocusedEvent,
    /// 可见列首次出现（初始轻量状态）。
    InitialVisible,
    /// 隐藏列切回可见时的一次性刷新。
    ShownOnDemand,
    /// 可见列慢轮询到期。
    VisiblePoll,
    /// 手动重试/强制刷新。
    Manual,
}

impl RefreshReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::FocusSwitch => "focus-switch",
            Self::FocusedEvent => "focused-event",
            Self::InitialVisible => "initial-visible",
            Self::ShownOnDemand => "shown-on-demand",
            Self::VisiblePoll => "visible-poll",
            Self::Manual => "manual",
        }
    }
}

/// 调度器输出的刷新请求（按列下标 + 路径 + 原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshRequest {
    pub column_ix: usize,
    pub path: PathBuf,
    pub reason: RefreshReason,
}

/// 每列调度统计（测试断言三档降频行为）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotStats {
    pub tier: Option<ColumnTier>,
    pub watcher_active: bool,
    pub refreshes: u64,
    pub focused_events: u64,
    pub focused_switches: u64,
    pub initial_visible: u64,
    pub visible_polls: u64,
    pub shown_on_show: u64,
    pub merged_requests: u64,
    pub hidden_deferred: u64,
    pub last_refresh: Option<Instant>,
}

#[derive(Debug, Clone, Default)]
struct Slot {
    present: bool,
    tier: Option<ColumnTier>,
    watcher_active: bool,
    refreshes: u64,
    focused_events: u64,
    focused_switches: u64,
    initial_visible: u64,
    visible_polls: u64,
    shown_on_show: u64,
    merged_requests: u64,
    hidden_deferred: u64,
    pending_visible_requests: u64,
    needs_refresh_on_show: bool,
    last_refresh: Option<Instant>,
}

impl Slot {
    fn stats(&self) -> SlotStats {
        SlotStats {
            tier: self.tier,
            watcher_active: self.watcher_active,
            refreshes: self.refreshes,
            focused_events: self.focused_events,
            focused_switches: self.focused_switches,
            initial_visible: self.initial_visible,
            visible_polls: self.visible_polls,
            shown_on_show: self.shown_on_show,
            merged_requests: self.merged_requests,
            hidden_deferred: self.hidden_deferred,
            last_refresh: self.last_refresh,
        }
    }
}

/// 三档调度器（按仓库路径 key 保存槽位，列下标重排不丢状态）。
#[derive(Debug, Clone)]
pub struct ColumnScheduler {
    min_visible_interval: Duration,
    slots: HashMap<String, Slot>,
}

impl Default for ColumnScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl ColumnScheduler {
    pub fn new() -> Self {
        Self::with_visible_interval(VISIBLE_POLL_INTERVAL)
    }

    /// 自定义可见列最小轮询间隔（测试/配置用；默认必须 ≥
    /// [`VISIBLE_POLL_INTERVAL`]，见 [`Self::min_visible_interval`]）。
    pub fn with_visible_interval(min_visible_interval: Duration) -> Self {
        Self {
            min_visible_interval,
            slots: HashMap::new(),
        }
    }

    pub fn min_visible_interval(&self) -> Duration {
        self.min_visible_interval
    }

    pub fn tier_of(&self, path: &Path) -> Option<ColumnTier> {
        self.slots.get(&path_key(path)).and_then(|slot| slot.tier)
    }

    pub fn watcher_active(&self, path: &Path) -> bool {
        self.slots
            .get(&path_key(path))
            .is_some_and(|slot| slot.watcher_active)
    }

    pub fn active_watcher_count(&self) -> usize {
        self.slots
            .values()
            .filter(|slot| slot.present && slot.watcher_active)
            .count()
    }

    pub fn stats_for(&self, path: &Path) -> Option<SlotStats> {
        self.slots.get(&path_key(path)).map(Slot::stats)
    }

    /// 按模型当前分层同步调度器：`active == false` 时所有列按隐藏处理（分列
    /// 视图退出后停止 watcher/轮询与重加载）。返回需要立即刷新状态列的请求：
    /// - 任一层 → Focused：立即一次（[`RefreshReason::FocusSwitch`]）；
    /// - 首次出现/隐藏 → Visible：立即一次（`InitialVisible` / `ShownOnDemand`）；
    /// - Focused → Visible：不立即（刚在焦点状态刷新过，2s 后进入慢轮询）；
    /// - 任一层 → Hidden：不刷新，标记 `needs_refresh_on_show`。
    pub fn sync_tiers(
        &mut self,
        model: &ColumnModel,
        active: bool,
        now: Instant,
    ) -> Vec<RefreshRequest> {
        for slot in self.slots.values_mut() {
            slot.present = false;
        }
        let mut requests = Vec::new();
        for ix in 0..model.len() {
            let Some(path) = model.path_at(ix).map(Path::to_path_buf) else {
                continue;
            };
            let tier = if active {
                model.tier(ix)
            } else {
                ColumnTier::Hidden
            };
            let key = path_key(&path);
            let slot = self.slots.entry(key).or_default();
            slot.present = true;
            let previous = slot.tier;
            if previous == Some(tier) {
                continue;
            }
            slot.tier = Some(tier);
            match tier {
                ColumnTier::Focused => {
                    slot.watcher_active = true;
                    slot.pending_visible_requests = 0;
                    slot.needs_refresh_on_show = false;
                    slot.last_refresh = Some(now);
                    slot.refreshes += 1;
                    slot.focused_switches += 1;
                    requests.push(RefreshRequest {
                        column_ix: ix,
                        path,
                        reason: RefreshReason::FocusSwitch,
                    });
                }
                ColumnTier::Visible => {
                    slot.watcher_active = false;
                    slot.pending_visible_requests = 0;
                    if matches!(previous, Some(ColumnTier::Focused)) {
                        // 刚失去焦点：焦点期间已刷新，2s 后按可见慢轮询。
                        slot.needs_refresh_on_show = false;
                        slot.last_refresh = Some(now);
                    } else {
                        // 首次出现或从隐藏切回：立即刷新一次（按需）。
                        slot.needs_refresh_on_show = false;
                        slot.last_refresh = Some(now);
                        slot.refreshes += 1;
                        let reason = if previous.is_none() {
                            slot.initial_visible += 1;
                            RefreshReason::InitialVisible
                        } else {
                            slot.shown_on_show += 1;
                            RefreshReason::ShownOnDemand
                        };
                        requests.push(RefreshRequest {
                            column_ix: ix,
                            path,
                            reason,
                        });
                    }
                }
                ColumnTier::Hidden => {
                    slot.watcher_active = false;
                    slot.pending_visible_requests = 0;
                    slot.needs_refresh_on_show = true;
                }
            }
        }
        // 从模型移除的列按隐藏处理（停止 watcher/轮询）。
        for slot in self.slots.values_mut() {
            if !slot.present && slot.tier != Some(ColumnTier::Hidden) {
                slot.tier = Some(ColumnTier::Hidden);
                slot.watcher_active = false;
                slot.pending_visible_requests = 0;
                slot.needs_refresh_on_show = true;
            }
        }
        requests
    }

    /// 焦点列实时事件：立即刷新（返回 Some 立即动作；非焦点列返回 None）。
    pub fn request_focused_event(&mut self, path: &Path, now: Instant) -> bool {
        let slot = self.slots.entry(path_key(path)).or_default();
        if slot.tier != Some(ColumnTier::Focused) {
            // 非焦点列收到事件：可见列合并进慢轮询；隐藏列延后到切回。
            match slot.tier {
                Some(ColumnTier::Visible) => {
                    slot.pending_visible_requests += 1;
                }
                _ => {
                    slot.needs_refresh_on_show = true;
                    slot.hidden_deferred += 1;
                }
            }
            return false;
        }
        slot.watcher_active = true;
        slot.last_refresh = Some(now);
        slot.refreshes += 1;
        slot.focused_events += 1;
        true
    }

    /// 可见列上的刷新触发（事件/手动）：不立即执行，合并计入 pending；
    /// 由 [`Self::tick`] 在距上次刷新 ≥ 最小间隔时合并执行一次。隐藏列的
    /// 请求只标记按需刷新并计入 `hidden_deferred`。
    pub fn request_visible(&mut self, path: &Path, _now: Instant) -> bool {
        let slot = self.slots.entry(path_key(path)).or_default();
        match slot.tier {
            Some(ColumnTier::Visible) => {
                slot.pending_visible_requests += 1;
                false
            }
            Some(ColumnTier::Focused) => {
                // 焦点列走实时路径（调用方应使用 request_focused_event）。
                false
            }
            _ => {
                slot.needs_refresh_on_show = true;
                slot.hidden_deferred += 1;
                false
            }
        }
    }

    /// 周期 tick：可见列距上次刷新达到最小间隔（≥2s）时产出一个慢轮询
    /// 请求；期间积压的多个触发合并为这一次（`merged_requests` 计数）。
    /// 隐藏列与焦点列不会产出（焦点列由事件驱动，隐藏列按需）。
    pub fn tick(&mut self, model: &ColumnModel, now: Instant) -> Vec<RefreshRequest> {
        let mut requests = Vec::new();
        for ix in 0..model.len() {
            let Some(path) = model.path_at(ix).map(Path::to_path_buf) else {
                continue;
            };
            let key = path_key(&path);
            let Some(slot) = self.slots.get_mut(&key) else {
                continue;
            };
            if slot.tier != Some(ColumnTier::Visible) {
                continue;
            }
            let due = slot.last_refresh.is_none_or(|last| {
                now.saturating_duration_since(last) >= self.min_visible_interval
            });
            if !due {
                continue;
            }
            if slot.pending_visible_requests > 1 {
                slot.merged_requests += slot.pending_visible_requests - 1;
            }
            slot.pending_visible_requests = 0;
            slot.last_refresh = Some(now);
            slot.refreshes += 1;
            slot.visible_polls += 1;
            requests.push(RefreshRequest {
                column_ix: ix,
                path,
                reason: RefreshReason::VisiblePoll,
            });
        }
        requests
    }

    /// 手动强制刷新（重试按钮）：立即执行一次并重置计时；隐藏列仍按需延迟。
    pub fn force_refresh(&mut self, path: &Path, now: Instant) -> bool {
        let slot = self.slots.entry(path_key(path)).or_default();
        if slot.tier == Some(ColumnTier::Hidden) {
            slot.needs_refresh_on_show = true;
            slot.hidden_deferred += 1;
            return false;
        }
        slot.last_refresh = Some(now);
        slot.pending_visible_requests = 0;
        slot.refreshes += 1;
        true
    }

    /// 某列是否标记了「切回时刷新一次」。
    pub fn needs_refresh_on_show(&self, path: &Path) -> bool {
        self.slots
            .get(&path_key(path))
            .is_some_and(|slot| slot.needs_refresh_on_show)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::model::ColumnModel;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bosk-scheduler-{name}"))
    }

    #[test]
    fn default_visible_interval_is_at_least_two_seconds() {
        let scheduler = ColumnScheduler::new();
        assert!(
            scheduler.min_visible_interval() >= Duration::from_secs(2),
            "可见列慢轮询必须 ≥2s，实际 {:?}",
            scheduler.min_visible_interval()
        );
        assert_eq!(VISIBLE_POLL_INTERVAL, Duration::from_secs(2));
    }

    #[test]
    fn three_tiers_focused_realtime_visible_slow_hidden_on_demand() {
        let mut model = ColumnModel::new();
        let a = path("tier-a");
        let b = path("tier-b");
        let c = path("tier-c");
        model.add_column(&a, Some(300.0));
        model.add_column(&b, Some(300.0));
        model.add_column(&c, Some(300.0));
        model.focus(0);
        model.collapse(2);

        let t0 = Instant::now();
        let mut scheduler = ColumnScheduler::new();
        let initial = scheduler.sync_tiers(&model, true, t0);
        assert_eq!(initial.len(), 2, "焦点列 + 可见列各首次刷新一次");
        assert_eq!(initial[0].path, a);
        assert_eq!(initial[0].reason, RefreshReason::FocusSwitch);
        assert_eq!(initial[1].path, b);
        assert_eq!(initial[1].reason, RefreshReason::InitialVisible);
        assert!(scheduler.watcher_active(&a));
        assert!(!scheduler.watcher_active(&b));
        assert!(!scheduler.watcher_active(&c));
        assert_eq!(scheduler.tier_of(&a), Some(ColumnTier::Focused));
        assert_eq!(scheduler.tier_of(&b), Some(ColumnTier::Visible));
        assert_eq!(scheduler.tier_of(&c), Some(ColumnTier::Hidden));
        assert_eq!(scheduler.active_watcher_count(), 1);
        // 隐藏列未刷新，标记按需。
        assert_eq!(scheduler.stats_for(&c).unwrap().refreshes, 0);
        assert!(scheduler.needs_refresh_on_show(&c));

        // 焦点列：实时事件，每次立即刷新。
        for step in 0..3 {
            let when = t0 + Duration::from_millis(100 * (step + 1));
            assert!(scheduler.request_focused_event(&a, when));
        }
        let stats_a = scheduler.stats_for(&a).unwrap();
        assert_eq!(stats_a.focused_events, 3);
        assert_eq!(stats_a.refreshes, 4, "焦点切换 1 次 + 实时事件 3 次");
        assert!(stats_a.watcher_active);

        // 可见列：短时间多次触发合并，未到 2s 不得刷新。
        assert!(!scheduler.request_visible(&b, t0 + Duration::from_millis(200)));
        assert!(!scheduler.request_visible(&b, t0 + Duration::from_millis(700)));
        assert!(!scheduler.request_visible(&b, t0 + Duration::from_millis(1500)));
        let not_due = scheduler.tick(&model, t0 + Duration::from_millis(1999));
        assert!(not_due.is_empty(), "不足 2s 不得慢轮询渲染");
        let due = scheduler.tick(&model, t0 + Duration::from_secs(2));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].path, b);
        assert_eq!(due[0].reason, RefreshReason::VisiblePoll);
        let stats_b = scheduler.stats_for(&b).unwrap();
        assert_eq!(stats_b.visible_polls, 1);
        assert_eq!(
            stats_b.merged_requests, 2,
            "3 个触发合并为 1 次刷新，其余 2 个计入合并"
        );
        assert_eq!(stats_b.refreshes, 2, "初始 1 次 + 慢轮询 1 次");
        // 刚轮询完，再 tick 不重复刷新。
        assert!(
            scheduler
                .tick(&model, t0 + Duration::from_millis(2600))
                .is_empty()
        );
        // 满 2s 后再轮询一次（即使没有额外触发，慢轮询周期继续）。
        let next = scheduler.tick(&model, t0 + Duration::from_secs(4));
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].path, b);
        assert_eq!(scheduler.stats_for(&b).unwrap().visible_polls, 2);

        // 隐藏列：请求延后、不轮询、不监听。
        assert!(!scheduler.request_visible(&c, t0 + Duration::from_millis(500)));
        assert!(!scheduler.request_focused_event(&c, t0 + Duration::from_millis(600)));
        assert!(
            scheduler
                .tick(&model, t0 + Duration::from_secs(30))
                .iter()
                .all(|r| r.path != c)
        );
        let stats_c = scheduler.stats_for(&c).unwrap();
        assert_eq!(stats_c.refreshes, 0);
        assert_eq!(stats_c.hidden_deferred, 2);
        assert!(scheduler.needs_refresh_on_show(&c));

        // 隐藏列切回可见：恰好刷新一次（ShownOnDemand），之后恢复慢轮询。
        model.restore(2);
        let show_time = t0 + Duration::from_secs(31);
        let shown = scheduler.sync_tiers(&model, true, show_time);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].path, c);
        assert_eq!(shown[0].reason, RefreshReason::ShownOnDemand);
        let stats_c = scheduler.stats_for(&c).unwrap();
        assert_eq!(stats_c.shown_on_show, 1);
        assert_eq!(stats_c.refreshes, 1);
        assert!(!scheduler.needs_refresh_on_show(&c));
        // 再次 sync_tiers 幂等，不重复刷新。
        assert!(scheduler.sync_tiers(&model, true, show_time).is_empty());
        assert!(
            scheduler
                .tick(&model, show_time + Duration::from_millis(1500))
                .iter()
                .all(|request| request.path != c),
            "恢复后的列不足 2s 不得慢轮询"
        );
        let polled = scheduler.tick(&model, show_time + Duration::from_secs(2));
        let c_polls: Vec<_> = polled.iter().filter(|request| request.path == c).collect();
        assert_eq!(c_polls.len(), 1);
        assert_eq!(c_polls[0].reason, RefreshReason::VisiblePoll);
    }

    #[test]
    fn tier_transitions_stop_and_restart_watchers() {
        let mut model = ColumnModel::new();
        let a = path("trans-a");
        let b = path("trans-b");
        model.add_column(&a, Some(300.0));
        model.add_column(&b, Some(300.0));
        model.focus(0);
        let t0 = Instant::now();
        let mut scheduler = ColumnScheduler::new();
        scheduler.sync_tiers(&model, true, t0);
        assert!(scheduler.watcher_active(&a));
        assert!(!scheduler.watcher_active(&b));

        // 焦点切到 b：a 降为 Visible（停 watcher），b 升 Focused（起 watcher）。
        model.focus(1);
        let t1 = t0 + Duration::from_secs(1);
        let requests = scheduler.sync_tiers(&model, true, t1);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, b);
        assert_eq!(requests[0].reason, RefreshReason::FocusSwitch);
        assert!(!scheduler.watcher_active(&a));
        assert!(scheduler.watcher_active(&b));
        assert_eq!(scheduler.active_watcher_count(), 1);
        // a 刚失去焦点不立即刷新，2s 后才慢轮询。
        assert!(
            scheduler
                .tick(&model, t1 + Duration::from_millis(1500))
                .is_empty()
        );
        let polls = scheduler.tick(&model, t1 + Duration::from_secs(2));
        assert_eq!(polls.len(), 1);
        assert_eq!(polls[0].path, a);

        // 折叠焦点列 b：焦点回退到 a，b 变 Hidden（停 watcher）。
        model.collapse(1);
        let requests = scheduler.sync_tiers(&model, true, t1 + Duration::from_secs(3));
        assert!(requests.iter().all(|request| request.path != b));
        assert_eq!(scheduler.tier_of(&b), Some(ColumnTier::Hidden));
        assert!(!scheduler.watcher_active(&b));
        assert!(scheduler.watcher_active(&a));

        // 退出分列视图（active=false）：全部 Hidden、无 watcher、无请求。
        let requests = scheduler.sync_tiers(&model, false, t1 + Duration::from_secs(4));
        assert!(requests.is_empty());
        assert_eq!(scheduler.active_watcher_count(), 0);
        assert_eq!(scheduler.tier_of(&a), Some(ColumnTier::Hidden));
        assert!(
            scheduler
                .tick(&model, t1 + Duration::from_secs(20))
                .is_empty()
        );
    }

    #[test]
    fn manual_force_refresh_resets_timer_and_respects_hidden() {
        let mut model = ColumnModel::new();
        let a = path("force-a");
        let b = path("force-b");
        model.add_column(&a, Some(300.0));
        model.add_column(&b, Some(300.0));
        model.focus(0);
        model.collapse(1);
        let t0 = Instant::now();
        let mut scheduler = ColumnScheduler::new();
        scheduler.sync_tiers(&model, true, t0);
        assert!(scheduler.force_refresh(&a, t0 + Duration::from_secs(1)));
        assert_eq!(scheduler.stats_for(&a).unwrap().refreshes, 2);
        assert!(!scheduler.force_refresh(&b, t0 + Duration::from_secs(1)));
        assert_eq!(scheduler.stats_for(&b).unwrap().hidden_deferred, 1);
        assert!(scheduler.needs_refresh_on_show(&b));
    }
}
