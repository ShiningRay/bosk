//! 显示器刷新率检测与 vsync 等价预算口径（issue #129 / docs/plan.md §6.4）。
//!
//! §6.4「历史列表 / 文件树滚动」原文为「120Hz 屏 ≥ 110 FPS（60Hz 屏满帧），帧耗时 p99 < 16ms」。
//! 其中 110 FPS / p99 <16 ms 是 120Hz 屏判据；在 vsync 开启的 60Hz 屏上帧间隔被量化在
//! ~16.67 ms 的整数倍（1 帧周期），p99 <16 ms 物理上不可能达到，FPS 上限约为刷新率本身。
//! 本模块在刷新率**已知**（Windows 自动检测或用户显式 `--refresh-hz`）且 `<120 Hz` 时给出
//! 帧周期等价预算：
//! - p99 / 缓存命中首帧上限：`max(配置基准, vsync_p99_slack_factor * 1000 / refresh_hz)`
//!   （默认 1.2× 帧周期，60Hz 下约 20 ms，容忍调度抖动但仍拦截 2× 帧周期的漏帧 ≈33 ms）；
//! - FPS 下限：`min(配置基准, vsync_fps_ratio * refresh_hz)`
//!   （默认 0.98× 刷新率，要求接近满帧、不允许掉到半帧率）。
//!
//! 120 Hz 及以上结果与配置基准完全一致；刷新率未知时不做自动放宽（保持 §6.4 严格基准），
//! 除非用户显式设置 `refresh_hz` 或 `refresh_adaptive=false` 关闭。

use std::collections::BTreeMap;

use crate::config::Limits;

/// §6.4 判据对应的屏幕刷新率（Hz）。低于该刷新率的 vsync 屏采用帧周期等价换算。
pub const SPEC_REFRESH_HZ: f64 = 120.0;

/// 受 vsync 帧周期量化的预算键（滚动 p99、滚动 FPS、缓存命中首帧上屏）。
pub const VSYNC_LIMIT_KEYS: &[&str] = &[
    "scroll_p99_ms",
    "scroll_fps_min",
    "large_diff_scroll_p99_ms",
    "large_diff_scroll_fps_min",
    "status_scroll_p99_ms",
    "status_scroll_fps_min",
    "uigraph_scroll_p99_ms",
    "uigraph_scroll_fps_min",
    "commit_switch_cached_ms",
];

#[derive(Debug, Clone, PartialEq)]
pub struct RefreshResolution {
    pub requested_hz: u64,
    /// 用于判定与报告的刷新率；None 表示未知（不启用 vsync 自动等价口径）。
    pub effective_hz: Option<f64>,
    pub source: String,
}

impl RefreshResolution {
    pub fn describe(&self) -> String {
        match self.effective_hz {
            Some(hz) => format!(
                "refresh_hz={hz:.1} Hz（来源：{}；配置 refresh_hz={}）",
                self.source, self.requested_hz
            ),
            None => format!(
                "refresh_hz 未知（来源：{}；配置 refresh_hz={}）",
                self.source, self.requested_hz
            ),
        }
    }
}

/// 解析刷新率：显式配置 `refresh_hz > 0` 优先；否则尝试平台自动检测；检测不到返回 None。
pub fn resolve_refresh_hz(requested_hz: u64) -> RefreshResolution {
    if requested_hz > 0 {
        return RefreshResolution {
            requested_hz,
            effective_hz: Some(requested_hz as f64),
            source: "手动指定（--refresh-hz / --set refresh_hz / BOSK_PERF_REFRESH_HZ）"
                .to_string(),
        };
    }
    match detect_primary_refresh_hz() {
        Some(hz) if hz.is_finite() && hz > 1.0 && hz <= 1000.0 => RefreshResolution {
            requested_hz,
            effective_hz: Some(hz),
            source: "Windows EnumDisplaySettingsW 主显示器自动检测".to_string(),
        },
        _ => RefreshResolution {
            requested_hz,
            effective_hz: None,
            source: "自动检测不可用（非 Windows 或查询失败），保持严格基准阈值".to_string(),
        },
    }
}

#[cfg(target_os = "windows")]
fn detect_primary_refresh_hz() -> Option<f64> {
    windows_impl::primary_refresh_hz()
}

#[cfg(not(target_os = "windows"))]
fn detect_primary_refresh_hz() -> Option<f64> {
    None
}

#[cfg(target_os = "windows")]
mod windows_impl {
    #[repr(C)]
    struct DevModeW {
        dm_device_name: [u16; 32],
        dm_spec_version: u16,
        dm_driver_version: u16,
        dm_size: u16,
        dm_driver_extra: u16,
        dm_fields: u32,
        dm_position_x: i32,
        dm_position_y: i32,
        dm_display_orientation: u32,
        dm_display_fixed_output: u32,
        dm_color: i16,
        dm_duplex: i16,
        dm_y_resolution: i16,
        dm_tt_option: i16,
        dm_collate: i16,
        dm_form_name: [u16; 32],
        dm_log_pixels: u16,
        dm_bits_per_pel: u32,
        dm_pels_width: u32,
        dm_pels_height: u32,
        dm_display_flags: u32,
        dm_display_frequency: u32,
        dm_icm_method: u32,
        dm_icm_intent: u32,
        dm_media_type: u32,
        dm_dither_type: u32,
        dm_reserved1: u32,
        dm_reserved2: u32,
        dm_panning_width: u32,
        dm_panning_height: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplaySettingsW(
            lpsz_device_name: *const u16,
            i_mode_num: i32,
            lp_dev_mode: *mut DevModeW,
        ) -> i32;
    }

    const ENUM_CURRENT_SETTINGS: i32 = -1;

    pub fn primary_refresh_hz() -> Option<f64> {
        // SAFETY: 仅传入本进程内合法大小的 DEVMODEW 缓冲与空设备名（主显示器），
        // Windows 保证写入前检查 dmSize。
        unsafe {
            let mut mode: DevModeW = std::mem::zeroed();
            mode.dm_size = std::mem::size_of::<DevModeW>() as u16;
            let ok = EnumDisplaySettingsW(
                std::ptr::null(),
                ENUM_CURRENT_SETTINGS,
                &mut mode as *mut DevModeW,
            );
            if ok != 0 && mode.dm_display_frequency > 0 {
                Some(mode.dm_display_frequency as f64)
            } else {
                None
            }
        }
    }

    #[cfg(test)]
    mod layout_tests {
        use super::*;

        #[test]
        fn devmode_layout_matches_win32() {
            assert_eq!(std::mem::size_of::<DevModeW>(), 220);
            assert_eq!(std::mem::offset_of!(DevModeW, dm_display_frequency), 184);
        }
    }
}

/// 纯函数：计算某预算键在指定刷新率下的 vsync 等效值；不需要调整时返回 None。
pub fn vsync_equivalent_value(
    limit_key: &str,
    base_value: f64,
    refresh_hz: f64,
    p99_factor: f64,
    fps_ratio: f64,
) -> Option<f64> {
    if !refresh_hz.is_finite() || refresh_hz <= 0.0 || refresh_hz >= SPEC_REFRESH_HZ {
        return None;
    }
    match limit_key {
        "scroll_p99_ms"
        | "large_diff_scroll_p99_ms"
        | "status_scroll_p99_ms"
        | "uigraph_scroll_p99_ms"
        | "commit_switch_cached_ms" => {
            let floor = p99_factor * (1000.0 / refresh_hz);
            let value = base_value.max(floor);
            let changed = (value - base_value).abs() > 1e-9;
            changed.then_some(value)
        }
        "scroll_fps_min"
        | "large_diff_scroll_fps_min"
        | "status_scroll_fps_min"
        | "uigraph_scroll_fps_min" => {
            let cap = fps_ratio * refresh_hz;
            let value = base_value.min(cap);
            let changed = (value - base_value).abs() > 1e-9;
            changed.then_some(value)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VsyncAdjustment {
    pub refresh_hz: f64,
    pub frame_period_ms: f64,
    /// 实际发生调整的 `limit_key` → 追加到目标列括号说明的文本。
    pub notes_by_limit_key: BTreeMap<String, String>,
    pub summary_note: String,
}

/// 在副本预算上应用 vsync 等效阈值（不修改原始 `Limits` 语义，仅由调用方显式调用）。
/// 返回调整详情；`refresh_adaptive == false` 或刷新率不满足条件时返回 `None`。
pub fn apply_vsync_adjustment(
    limits: &mut Limits,
    budget_general: &crate::config::General,
    refresh_hz: f64,
) -> Option<VsyncAdjustment> {
    if !budget_general.refresh_adaptive {
        return None;
    }
    if !refresh_hz.is_finite() || refresh_hz <= 0.0 || refresh_hz >= SPEC_REFRESH_HZ {
        return None;
    }
    let period_ms = 1000.0 / refresh_hz;
    let p99_factor = budget_general.vsync_p99_slack_factor;
    let fps_ratio = budget_general.vsync_fps_ratio;
    let mut notes = BTreeMap::new();
    for key in VSYNC_LIMIT_KEYS {
        let Some(spec) = limits.get(key) else {
            continue;
        };
        let Some(new_value) =
            vsync_equivalent_value(key, spec.value, refresh_hz, p99_factor, fps_ratio)
        else {
            continue;
        };
        let is_fps = key.ends_with("_min");
        let unit = if is_fps { "fps" } else { "ms" };
        let formula = if is_fps {
            format!(
                "min({}，{:.2}×{:.0}={:.2} fps)",
                crate::report::format_quantity(spec.value, unit),
                fps_ratio,
                refresh_hz,
                fps_ratio * refresh_hz
            )
        } else {
            format!(
                "max({}，{:.2}×{:.2} ms={:.2} ms)",
                crate::report::format_quantity(spec.value, unit),
                p99_factor,
                period_ms,
                p99_factor * period_ms
            )
        };
        let symbol = spec.direction.symbol();
        notes.insert(
            (*key).to_string(),
            format!(
                "vsync 等价口径（{:.0}Hz，帧周期 {:.2}ms）：基准 {symbol}{} → {formula}；§6.4 120Hz 基准不放宽",
                refresh_hz,
                period_ms,
                crate::report::format_quantity(spec.value, unit),
            ),
        );
        limits.set(key, new_value).ok()?;
    }
    if notes.is_empty() {
        return None;
    }
    let summary_note = format!(
        "滚动/缓存首帧预算采用 {:.0}Hz vsync 帧周期等价口径（帧周期 {:.2} ms）：p99 与缓存首帧上限 = max(§6.4 基准, {:.2}×帧周期)，滚动 FPS 下限 = min(§6.4 基准, {:.2}×刷新率)；120Hz 及以上屏阈值不变，未启用 --relax/--ci 放宽。",
        refresh_hz, period_ms, p99_factor, fps_ratio
    );
    Some(VsyncAdjustment {
        refresh_hz,
        frame_period_ms: period_ms,
        notes_by_limit_key: notes,
        summary_note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Budget;

    #[test]
    fn formula_keeps_120hz_spec_and_derives_60hz_equivalent() {
        // 120Hz：完全等于 §6.4 基准。
        assert_eq!(
            vsync_equivalent_value("scroll_p99_ms", 16.0, 120.0, 1.2, 0.98),
            None
        );
        assert_eq!(
            vsync_equivalent_value("scroll_fps_min", 110.0, 120.0, 1.2, 0.98),
            None
        );
        // 60Hz：p99 = 1.2 * 16.6667 = 20ms；fps = 0.98 * 60 = 58.8。
        let p99 = vsync_equivalent_value("scroll_p99_ms", 16.0, 60.0, 1.2, 0.98).unwrap();
        assert!((p99 - 20.0).abs() < 1e-9);
        let fps = vsync_equivalent_value("scroll_fps_min", 110.0, 60.0, 1.2, 0.98).unwrap();
        assert!((fps - 58.8).abs() < 1e-9);
        // 59Hz（驱动整数报告）：1.2 * 1000/59 ≈ 20.34ms。
        let p99_59 = vsync_equivalent_value("scroll_p99_ms", 16.0, 59.0, 1.2, 0.98).unwrap();
        assert!((p99_59 - 20.338983).abs() < 1e-5);
        // 未触发下限的更松用户值保留（max/min 幂等）。
        assert_eq!(
            vsync_equivalent_value("scroll_p99_ms", 25.0, 60.0, 1.2, 0.98),
            None
        );
        assert_eq!(
            vsync_equivalent_value("scroll_fps_min", 50.0, 60.0, 1.2, 0.98),
            None
        );
        assert_eq!(
            vsync_equivalent_value("graph_first_paint_ms", 300.0, 60.0, 1.2, 0.98),
            None
        );
    }

    #[test]
    fn apply_adjustment_updates_limits_and_respects_toggle() {
        let budget = Budget::embedded().unwrap();
        let mut limits = budget.limits.clone();
        let adj = apply_vsync_adjustment(&mut limits, &budget.general, 60.0).expect("60Hz adjusts");
        assert!((limits.scroll_p99_ms - 20.0).abs() < 1e-9);
        assert!((limits.large_diff_scroll_p99_ms - 20.0).abs() < 1e-9);
        assert!((limits.uigraph_scroll_p99_ms - 20.0).abs() < 1e-9);
        assert!((limits.status_scroll_p99_ms - 20.0).abs() < 1e-9);
        assert!((limits.scroll_fps_min - 58.8).abs() < 1e-9);
        assert!((limits.commit_switch_cached_ms - 20.0).abs() < 1e-9);
        // 非 vsync 相关预算完全不变。
        assert_eq!(limits.commit_switch_ms, 80.0);
        assert_eq!(limits.graph_first_paint_ms, 300.0);
        assert_eq!(limits.rss_max_mb, 500.0);
        assert!(adj.notes_by_limit_key.contains_key("scroll_p99_ms"));

        let mut off_limits = budget.limits.clone();
        let mut off_general = budget.general.clone();
        off_general.refresh_adaptive = false;
        assert!(apply_vsync_adjustment(&mut off_limits, &off_general, 60.0).is_none());
        assert_eq!(off_limits.scroll_p99_ms, 16.0);

        // 120Hz 高刷屏不调整。
        assert!(apply_vsync_adjustment(&mut limits, &budget.general, 120.0).is_none());
    }
}
