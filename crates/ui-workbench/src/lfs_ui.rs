//! Git LFS 仓库检测提示与详情（issue #126 / docs/plan.md §7 Phase 3）。
//!
//! - 只读复用 `crates/lfs` 公开接口（[`lfs::repo_lfs_usage_with`] / [`LfsOptions`] /
//!   [`lfs::InstallHint`]），不在 `ui-workbench` 重写 `.gitattributes` / 指针解析。
//! - 仓库使用 LFS 而 `git lfs` 未安装时，在 Workbench 仓库区横幅与底部状态栏、
//!   Preferences → Repository 详情里展示原始 [`lfs::InstallHint`] 文案；**绝不自动安装**
//!   （不执行 `git lfs install`、不改 git config、不联网下载）。
//! - 多标签按仓库路径缓存结果：切标签立即读该标签缓存并对活动仓库刷新；后台扫描用
//!   per-repo `request_id` 防竞态，迟到结果只更新对应仓库，不污染当前活动标签提示。
//! - 后台线程跑子进程扫描，主线程渲染只读轻量 [`LfsStatusSummary`]（计数 + 短文案），
//!   详情行数封顶 [`MAX_LFS_DETAIL_ROWS`]，遵守非虚拟列表行数纪律。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui_kit::component::button::Button;
use gpui_kit::component::setting::{SettingGroup, SettingItem};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ElementId, Global, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px, rgb,
};
use lfs::{LfsOptions, LfsUsage};

use crate::preferences::SettingsGlobal;

/// Preferences Repository 详情里最多展示的规则/文件样本行数（远小于 100 非虚拟上限）。
pub const MAX_LFS_DETAIL_ROWS: usize = 20;

/// 测试注入的 LFS 子进程选项（生产不设置该 Global，使用默认 `git` + 环境）。
#[derive(Debug, Clone, Default)]
pub struct LfsTestOverrides {
    /// 覆盖传给 `repo_lfs_usage_with` 的 `LfsOptions`（git 路径 / PATH 等环境）。
    pub options: Option<LfsOptions>,
}

impl Global for LfsTestOverrides {}

/// 轻量渲染/状态栏摘要（不含大 Vec，渲染每帧克隆成本有界）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsStatusSummary {
    pub repo: PathBuf,
    pub loading: bool,
    /// 已完成的扫描次数（每完成一次扫描 +1，测试可据此确定性等待刷新完成）。
    pub seq: u64,
    pub lfs_installed: bool,
    pub version: Option<String>,
    pub uses_lfs: bool,
    pub rule_count: usize,
    pub pointer_count: usize,
    pub tracked_count: Option<usize>,
    /// 完整 `InstallHint::to_string()` 文案（仅当仓库使用 LFS 且 git lfs 未安装时存在）。
    pub hint_text: Option<String>,
    pub error: Option<String>,
}

impl LfsStatusSummary {
    /// 底部状态栏短标签。
    pub fn status_bar_label(&self) -> String {
        if self.hint_text.is_some() {
            return "LFS：未安装（仓库使用 LFS）".to_string();
        }
        if self.lfs_installed {
            if self.uses_lfs {
                let count = self.tracked_count.unwrap_or(self.pointer_count);
                return format!("LFS 已安装 · {count} 个文件");
            }
            return "LFS 已安装".to_string();
        }
        if self.error.is_some() {
            return "LFS：检测失败".to_string();
        }
        if self.loading {
            return "LFS：检测中…".to_string();
        }
        if self.seq > 0 {
            return "LFS：仓库未使用".to_string();
        }
        "LFS：未检测".to_string()
    }

    /// 状态栏可访问标签：有 InstallHint 时返回完整 `InstallHint` 文案（含 URL 与命令）。
    pub fn status_bar_aria(&self) -> String {
        self.hint_text.clone().unwrap_or_else(|| {
            format!(
                "{}（当前仓库：{}）",
                self.status_bar_label(),
                self.repo.display()
            )
        })
    }
}

/// Preferences Repository 详情快照（样本行已截断到上限）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsRepoDetails {
    pub summary: LfsStatusSummary,
    pub sample_lines: Vec<String>,
    pub omitted_count: usize,
}

#[derive(Debug, Clone, Default)]
struct RepoLfsRecord {
    usage: Option<LfsUsage>,
    version: Option<String>,
    loading: bool,
    seq: u64,
    error: Option<String>,
}

#[derive(Default)]
struct LfsUiShared {
    entries: HashMap<PathBuf, RepoLfsRecord>,
    request_ids: HashMap<PathBuf, u64>,
    next_request: u64,
    revision: u64,
}

/// 挂到 `App` 上的 LFS 扫描缓存全局（按仓库路径隔离）。
pub struct LfsUiRuntime {
    shared: Arc<Mutex<LfsUiShared>>,
}

impl Global for LfsUiRuntime {}

fn lock_shared(shared: &Arc<Mutex<LfsUiShared>>) -> MutexGuard<'_, LfsUiShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn shared_from(cx: &App) -> Option<Arc<Mutex<LfsUiShared>>> {
    cx.try_global::<LfsUiRuntime>().map(|g| g.shared.clone())
}

fn ensure_shared(cx: &mut App) -> Arc<Mutex<LfsUiShared>> {
    if !cx.has_global::<LfsUiRuntime>() {
        cx.set_global(LfsUiRuntime {
            shared: Arc::new(Mutex::new(LfsUiShared::default())),
        });
    }
    cx.global::<LfsUiRuntime>().shared.clone()
}

/// 注入 LFS 子进程测试选项（清旧缓存并递增 revision，下次请求按新选项重扫）。
pub fn configure_lfs_test_overrides(cx: &mut App, options: LfsOptions) {
    cx.set_global(LfsTestOverrides {
        options: Some(options),
    });
    if let Some(shared) = shared_from(cx) {
        let mut guard = lock_shared(&shared);
        guard.entries.clear();
        guard.request_ids.clear();
        guard.revision = guard.revision.wrapping_add(1);
    }
    cx.refresh_windows();
}

fn effective_lfs_options(cx: &App) -> LfsOptions {
    cx.try_global::<LfsTestOverrides>()
        .and_then(|o| o.options.clone())
        .unwrap_or_default()
}

/// 全局 LFS 缓存 revision（Workbench 后台泵据此触发重绘）。
pub fn lfs_runtime_revision(cx: &App) -> u64 {
    shared_from(cx)
        .map(|shared| lock_shared(&shared).revision)
        .unwrap_or(0)
}

/// 当前缓存中某仓库的轻量摘要（纯内存读取，不 spawn 子进程）。
pub fn lfs_summary_for_repo(cx: &App, repo: &Path) -> Option<LfsStatusSummary> {
    let shared = shared_from(cx)?;
    let guard = lock_shared(&shared);
    guard
        .entries
        .get(repo)
        .map(|record| summarize_record(repo, record))
}

fn summarize_record(repo: &Path, record: &RepoLfsRecord) -> LfsStatusSummary {
    let usage = record.usage.as_ref();
    LfsStatusSummary {
        repo: repo.to_path_buf(),
        loading: record.loading,
        seq: record.seq,
        lfs_installed: usage.is_some_and(|u| u.lfs_installed),
        version: record.version.clone(),
        uses_lfs: usage.is_some_and(LfsUsage::uses_lfs),
        rule_count: usage.map_or(0, |u| u.attributes.len()),
        pointer_count: usage.map_or(0, |u| u.pointer_files.len()),
        tracked_count: usage.and_then(|u| u.tracked_files.as_ref().map(Vec::len)),
        hint_text: usage.and_then(lfs_install_hint_text),
        error: record.error.clone(),
    }
}

/// 当前缓存中某仓库的有界详情样本（Preferences Repository 详情用）。
pub fn lfs_details_for_repo(cx: &App, repo: &Path, max_rows: usize) -> Option<LfsRepoDetails> {
    let max_rows = max_rows.min(MAX_LFS_DETAIL_ROWS);
    let shared = shared_from(cx)?;
    let guard = lock_shared(&shared);
    let record = guard.entries.get(repo)?;
    let mut lines = Vec::new();
    let mut total = 0usize;
    if let Some(usage) = &record.usage {
        let mut items: Vec<String> = Vec::new();
        for rule in &usage.attributes {
            items.push(format!(
                "规则 {}:{}  {}",
                rule.attributes_file.display(),
                rule.line_number,
                rule.pattern
            ));
        }
        if let Some(tracked) = &usage.tracked_files {
            for file in tracked {
                items.push(format!("LFS 跟踪文件  {}", file.path.display()));
            }
        }
        for pointer in &usage.pointer_files {
            items.push(format!("LFS 指针文件  {}", pointer.display()));
        }
        total = items.len();
        lines.extend(items.into_iter().take(max_rows));
    }
    Some(LfsRepoDetails {
        summary: summarize_record(repo, record),
        omitted_count: total.saturating_sub(lines.len()),
        sample_lines: lines,
    })
}

/// 仓库 `InstallHint` 展示文案（严格取 `lfs::InstallHint` Display，不改写语义）。
pub fn lfs_install_hint_text(usage: &LfsUsage) -> Option<String> {
    usage.install_hint.as_ref().map(ToString::to_string)
}

/// 请求后台扫描某仓库 LFS 使用情况。
///
/// - `force = false`：若已有缓存结果或正在扫描则直接返回（用于首屏自动加载，避免每帧重扫）。
/// - `force = true`：总是发起新扫描并递增 per-repo `request_id`，旧请求迟到结果被忽略。
pub fn request_lfs_scan(cx: &mut App, repo: PathBuf, force: bool) {
    let shared = ensure_shared(cx);
    let request_id = {
        let mut guard = lock_shared(&shared);
        if let Some(existing) = guard.entries.get(&repo)
            && (existing.loading
                || (!force && (existing.usage.is_some() || existing.error.is_some())))
        {
            return;
        }
        guard.next_request = guard.next_request.wrapping_add(1);
        let request_id = guard.next_request;
        guard.request_ids.insert(repo.clone(), request_id);
        let record = guard.entries.entry(repo.clone()).or_default();
        record.loading = true;
        record.error = None;
        guard.revision = guard.revision.wrapping_add(1);
        request_id
    };

    let options = effective_lfs_options(cx);
    cx.spawn(async move |cx| {
        let scan_repo = repo.clone();
        let (result, version) = cx
            .background_executor()
            .spawn(async move {
                let usage =
                    lfs::repo_lfs_usage_with(&scan_repo, &options).map_err(|err| err.to_string());
                let version = usage
                    .as_ref()
                    .ok()
                    .filter(|u| u.lfs_installed)
                    .and_then(|_| lfs::lfs_version_with(&options).ok().map(|v| v.version));
                (usage, version)
            })
            .await;
        cx.update(move |cx| {
            {
                let mut guard = lock_shared(&shared);
                if guard.request_ids.get(&repo).copied() != Some(request_id) {
                    return;
                }
                let record = guard.entries.entry(repo).or_default();
                record.loading = false;
                record.seq = record.seq.wrapping_add(1);
                match result {
                    Ok(usage) => {
                        record.usage = Some(usage);
                        record.version = version;
                        record.error = None;
                    }
                    Err(message) => {
                        record.usage = None;
                        record.version = None;
                        record.error = Some(message);
                    }
                }
                guard.revision = guard.revision.wrapping_add(1);
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

/// Workbench 仓库区 LFS InstallHint 横幅（只在 `summary.hint_text` 存在时调用）。
pub fn render_lfs_hint_banner(summary: &LfsStatusSummary, cx: &App) -> AnyElement {
    let hint = summary.hint_text.clone().unwrap_or_default();
    let repo = summary.repo.clone();
    let loading = summary.loading;
    let muted = cx.theme().muted_foreground;
    h_flex()
        .id(ElementId::Name(SharedString::from("workbench-lfs-banner")))
        .test_support()
        .aria_label(SharedString::from(hint.clone()))
        .w_full()
        .flex_none()
        .px_3()
        .py_2()
        .gap_3()
        .items_center()
        .bg(rgb(0x2a2214))
        .border_b_1()
        .border_color(rgb(0x6e5624))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(
                            "workbench-lfs-hint-text",
                        )))
                        .test_support()
                        .aria_label(SharedString::from(hint))
                        .text_sm()
                        .text_color(rgb(0xf0c36d))
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "Git LFS 提示：{}",
                            summary.hint_text.as_deref().unwrap_or("")
                        ))),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(muted)
                        .whitespace_normal()
                        .child(SharedString::from(format!(
                            "不会自动安装 Git LFS（不修改 git config）。仓库：{} · .gitattributes 规则 {} 条 · 指针文件 {} 个",
                            summary.repo.display(),
                            summary.rule_count,
                            summary.pointer_count
                        ))),
                ),
        )
        .child(
            Button::new("workbench-lfs-refresh")
                .label(if loading { "检测中…" } else { "重新检测 LFS" })
                .small()
                .outline()
                .disabled(loading)
                .on_click(move |_, _, cx: &mut App| {
                    request_lfs_scan(cx, repo.clone(), true);
                }),
        )
        .into_any_element()
}

/// Preferences → Repository 的 Git LFS 分组（只读状态 + 详情 + 显式刷新）。
pub fn repository_lfs_group() -> SettingGroup {
    SettingGroup::new()
        .title("Git LFS（仓库检测 · #126）")
        .items([repository_lfs_item()])
}

fn repository_lfs_item() -> SettingItem {
    SettingItem::render(|_, _, cx| {
        let repo = cx
            .try_global::<SettingsGlobal>()
            .and_then(|g| g.store.repo_path().map(Path::to_path_buf));
        if let Some(repo_path) = &repo {
            // 首次进入该页且无缓存时触发一次后台扫描；已有结果不重复扫。
            request_lfs_scan(cx, repo_path.clone(), false);
        }
        let muted = cx.theme().muted_foreground;
        let mut column = v_flex()
            .gap_2()
            .w_full()
            .child(div().text_sm().child("Git LFS 使用与安装状态（只读）"));

        let Some(repo_path) = repo else {
            return column
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("prefs-lfs-summary")))
                        .test_support()
                        .aria_label("未打开仓库：LFS 检测不可用")
                        .text_sm()
                        .text_color(muted)
                        .child("未打开仓库：请先打开一个仓库标签后再检测 LFS。"),
                )
                .into_any_element();
        };
        let repo_for_button = repo_path.clone();

        let summary = lfs_summary_for_repo(cx, &repo_path);
        let summary_line = match &summary {
            Some(s) => {
                let mut line = format!(
                    "仓库 {}：git lfs {}",
                    repo_path.display(),
                    if s.lfs_installed {
                        "已安装"
                    } else {
                        "未安装"
                    }
                );
                if let Some(version) = &s.version {
                    line.push_str(&format!("（版本 {version}）"));
                }
                line.push_str(&format!(
                    " · 规则 {} 条 · 指针 {} 个 · 跟踪文件 {}",
                    s.rule_count,
                    s.pointer_count,
                    s.tracked_count
                        .map_or_else(|| "未知".to_string(), |n| n.to_string())
                ));
                if s.loading {
                    line.push_str(" · 正在刷新…");
                }
                line
            }
            None => format!("仓库 {}：LFS 检测中…", repo_path.display()),
        };

        column = column.child(
            h_flex()
                .gap_2()
                .w_full()
                .items_center()
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from("prefs-lfs-summary")))
                        .test_support()
                        .aria_label(summary_line.clone())
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .whitespace_normal()
                        .child(SharedString::from(summary_line)),
                )
                .child(
                    Button::new("prefs-lfs-refresh")
                        .label("刷新 LFS 检测")
                        .small()
                        .outline()
                        .disabled(summary.as_ref().is_some_and(|s| s.loading))
                        .on_click(move |_, _, cx: &mut App| {
                            request_lfs_scan(cx, repo_for_button.clone(), true);
                        }),
                ),
        );

        if let Some(hint) = summary.as_ref().and_then(|s| s.hint_text.clone()) {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("prefs-lfs-hint")))
                    .test_support()
                    .aria_label(hint.clone())
                    .text_sm()
                    .text_color(rgb(0xf0b44c))
                    .whitespace_normal()
                    .child(SharedString::from(hint)),
            );
        }
        if let Some(error) = summary.as_ref().and_then(|s| s.error.clone()) {
            column = column.child(
                div()
                    .id(ElementId::Name(SharedString::from("prefs-lfs-error")))
                    .test_support()
                    .aria_label(format!("LFS 检测失败：{error}"))
                    .text_sm()
                    .text_color(rgb(0xf87171))
                    .child(SharedString::from(format!("LFS 检测失败：{error}"))),
            );
        }
        if let Some(details) = lfs_details_for_repo(cx, &repo_path, MAX_LFS_DETAIL_ROWS)
            && !details.sample_lines.is_empty()
        {
            let mut list = v_flex().gap_1().w_full();
            for (ix, line) in details.sample_lines.iter().enumerate() {
                list = list.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "prefs-lfs-detail-{ix}"
                        ))))
                        .test_support()
                        .aria_label(line.clone())
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(SharedString::from(line.clone())),
                );
            }
            if details.omitted_count > 0 {
                list = list.child(div().text_size(px(11.0)).text_color(muted).child(
                    SharedString::from(format!(
                        "… 其余 {} 项省略（仅展示前 {MAX_LFS_DETAIL_ROWS} 项）",
                        details.omitted_count
                    )),
                ));
            }
            column = column.child(list);
        }
        column.into_any_element()
    })
    .id("repository-lfs-item")
    .keywords(["LFS", "Git LFS", "git-lfs", "filter=lfs", "InstallHint"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bosk-lfs-ui-unit-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_in(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn make_lfs_repo() -> PathBuf {
        let repo = temp_dir("repo");
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["config", "user.email", "lfs-test@example.com"]);
        git_in(&repo, &["config", "user.name", "LFS Test"]);
        git_in(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "lfs repo\n").unwrap();
        std::fs::write(
            repo.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n*.psd filter=lfs\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("assets")).unwrap();
        std::fs::write(
            repo.join("assets/pointer.bin"),
            format!(
                "{}\noid sha256:{}\nsize 4096\n",
                lfs::LFS_POINTER_HEADER,
                "a".repeat(64)
            ),
        )
        .unwrap();
        git_in(&repo, &["add", "README.md"]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    #[test]
    fn missing_lfs_on_real_repo_produces_exact_install_hint_without_touching_git_config() {
        let repo = make_lfs_repo();
        let config_path = repo.join(".git/config");
        let before = std::fs::read(&config_path).unwrap();
        // 隔离 PATH（空目录）+ 显式不存在的 git 程序两种缺失形态都不报 panic。
        let isolated_path = temp_dir("empty-path");
        let options = LfsOptions::new()
            .with_git_program(isolated_path.join("git-not-installed"))
            .with_env("PATH", &isolated_path);
        let usage = lfs::repo_lfs_usage_with(&repo, &options).expect("scan lfs usage");
        assert!(usage.uses_lfs());
        assert!(!usage.lfs_installed);
        assert!(usage.tracked_files.is_none());
        assert_eq!(usage.install_hint.as_ref(), Some(&lfs::install_hint()));
        let hint_text = lfs_install_hint_text(&usage).unwrap();
        assert_eq!(hint_text, usage.install_hint.as_ref().unwrap().to_string());
        assert!(hint_text.contains("https://git-lfs.com"), "{hint_text}");
        assert!(hint_text.contains("git lfs install"), "{hint_text}");
        assert!(hint_text.contains("not installed"), "{hint_text}");

        let record = RepoLfsRecord {
            usage: Some(usage.clone()),
            version: None,
            loading: false,
            seq: 1,
            error: None,
        };
        let summary = summarize_record(&repo, &record);
        assert_eq!(summary.status_bar_label(), "LFS：未安装（仓库使用 LFS）");
        assert_eq!(summary.status_bar_aria(), hint_text);

        let after = std::fs::read(&config_path).unwrap();
        assert_eq!(
            before, after,
            "LFS 检测绝不能运行 git lfs install 改 git config"
        );
        assert!(!String::from_utf8_lossy(&after).contains("filter.lfs"));
        let _ = std::fs::remove_dir_all(repo);
        let _ = std::fs::remove_dir_all(isolated_path);
    }

    #[test]
    fn non_lfs_repo_has_no_install_hint_even_when_lfs_missing() {
        let repo = temp_dir("plain-repo");
        git_in(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "plain\n").unwrap();
        let options =
            LfsOptions::new().with_git_program(temp_dir("missing-bin").join("git-missing"));
        let usage = lfs::repo_lfs_usage_with(&repo, &options).unwrap();
        assert!(!usage.uses_lfs());
        assert!(usage.install_hint.is_none());
        assert!(lfs_install_hint_text(&usage).is_none());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn status_bar_summary_covers_installed_loading_and_error_states() {
        let repo = PathBuf::from("/tmp/bosk-lfs-summary-test");
        let installed_usage = LfsUsage {
            attributes: Vec::new(),
            tracked_files: Some(vec![lfs::LfsTrackedFile {
                path: PathBuf::from("a.bin"),
                oid: "abcdef123456".to_string(),
                status: Some('*'),
            }]),
            pointer_files: Vec::new(),
            lfs_installed: true,
            warning: None,
            install_hint: None,
        };
        let installed = summarize_record(
            &repo,
            &RepoLfsRecord {
                usage: Some(installed_usage),
                version: Some("3.7.1".to_string()),
                loading: false,
                seq: 1,
                error: None,
            },
        );
        assert_eq!(installed.status_bar_label(), "LFS 已安装 · 1 个文件");
        assert!(installed.hint_text.is_none());

        let loading = RepoLfsRecord {
            loading: true,
            ..RepoLfsRecord::default()
        };
        assert_eq!(
            summarize_record(&repo, &loading).status_bar_label(),
            "LFS：检测中…"
        );
        let failed = RepoLfsRecord {
            loading: false,
            error: Some("repo unreadable".to_string()),
            ..RepoLfsRecord::default()
        };
        assert_eq!(
            summarize_record(&repo, &failed).status_bar_label(),
            "LFS：检测失败"
        );
    }
}
