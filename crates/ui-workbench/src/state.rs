//! 布局持久化模型与存储（issue #16：Dock Layout JSON 序列化保存与恢复）。
//!
//! 文件形态：`<state-dir>/workbench-layout.json`
//! ```json
//! { "version": 1, "active_tab": 0,
//!   "tabs": [ { "path": "…", "dock": { …gpui-base DockAreaState… } } ] }
//! ```
//! `dock` 字段直接复用 gpui-base 的 [`DockAreaState`]（serde schema 冻结），
//! 本模块只包一层「标签列表 + 活动标签」。默认目录为平台应用数据目录下的
//! `bosk/`（Windows `%APPDATA%`、macOS `~/Library/Application Support`、
//! Linux `$XDG_CONFIG_HOME` 或 `~/.config`），可用 `--state-dir` 覆盖。

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use gpui_kit::component::dock::DockAreaState;
use serde::{Deserialize, Serialize};

/// 持久化 schema 版本；不匹配则视为过期布局，整体放弃恢复。
pub const STATE_VERSION: u32 = 1;
pub const LAYOUT_FILE_NAME: &str = "workbench-layout.json";

/// 一次 workbench 会话的持久化状态：标签列表 + 活动标签 + 每标签的 Dock 布局。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkbenchState {
    pub version: u32,
    pub active_tab: usize,
    pub tabs: Vec<TabState>,
}

/// 一个仓库标签：仓库路径 + 该标签自己的 Dock 布局（面板位置、分组、活动面板）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    pub path: String,
    pub dock: DockAreaState,
}

impl WorkbenchState {
    pub fn new(active_tab: usize, tabs: Vec<TabState>) -> Self {
        Self {
            version: STATE_VERSION,
            active_tab,
            tabs,
        }
    }

    /// 恢复前的合法性检查：版本匹配、活动标签落位。
    pub fn usable(&self) -> bool {
        self.version == STATE_VERSION && !self.tabs.is_empty()
    }

    /// 活动标签索引（越界钳到最后一签）。
    pub fn clamped_active(&self) -> usize {
        self.active_tab.min(self.tabs.len().saturating_sub(1))
    }
}

/// 布局文件存取。写入为「临时文件 + rename」的原子替换。
#[derive(Debug, Clone)]
pub struct LayoutStore {
    dir: PathBuf,
}

impl LayoutStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn file(&self) -> PathBuf {
        self.dir.join(LAYOUT_FILE_NAME)
    }

    /// 读布局。文件不存在返回 `Ok(None)`（首次启动）；解析失败返回
    /// `InvalidData` 错误（调用方应放弃恢复并回退默认布局，不得 panic）。
    pub fn load(&self) -> io::Result<Option<WorkbenchState>> {
        let text = match fs::read_to_string(self.file()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// 写布局：先建目录，再写临时文件后 rename 覆盖，避免半截 JSON。
    pub fn save(&self, state: &WorkbenchState) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_string_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.dir.join(format!("{LAYOUT_FILE_NAME}.tmp"));
        fs::write(&tmp, text)?;
        fs::rename(&tmp, self.file())
    }
}

/// 平台默认状态目录（`…/bosk`）。拿不到 HOME/APPDATA 时返回 `None`，
/// 调用方回退为不持久化。
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("bosk"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("bosk")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
            Some(PathBuf::from(dir).join("bosk"))
        } else {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("bosk"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::dock::{DockPlacement, DockState, PanelInfo, PanelState};
    use gpui_kit::{Axis, px};

    /// 与运行时默认布局同构的最小状态（center=CommitList、left=Sidebar、
    /// bottom=Diff/Status 双签），供序列化往返与结构断言使用。
    pub(crate) fn sample_workbench_state() -> WorkbenchState {
        let center_tab = PanelState {
            panel_name: "TabPanel".to_string(),
            children: vec![PanelState::new("CommitListPanel")],
            info: PanelInfo::tabs(0),
        };
        let center = PanelState {
            panel_name: "StackPanel".to_string(),
            children: vec![center_tab],
            info: PanelInfo::stack(vec![px(800.0)], Axis::Horizontal),
        };
        let left = DockState::new(
            PanelState {
                panel_name: "TabPanel".to_string(),
                children: vec![PanelState::new("SidebarPanel")],
                info: PanelInfo::tabs(0),
            },
            DockPlacement::Left,
            px(260.0),
            true,
        );
        let bottom = DockState::new(
            PanelState {
                panel_name: "TabPanel".to_string(),
                children: vec![PanelState::new("DiffPanel"), PanelState::new("StatusPanel")],
                info: PanelInfo::tabs(0),
            },
            DockPlacement::Bottom,
            px(220.0),
            true,
        );
        let dock = DockAreaState {
            version: Some(STATE_VERSION as usize),
            center,
            left_dock: Some(left),
            right_dock: None,
            bottom_dock: Some(bottom),
        };
        WorkbenchState::new(
            0,
            vec![TabState {
                path: r"C:\repos\demo".to_string(),
                dock,
            }],
        )
    }

    #[test]
    fn state_json_roundtrips() {
        let state = sample_workbench_state();
        let json = serde_json::to_string_pretty(&state).unwrap();
        let parsed: WorkbenchState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, state);
        assert!(parsed.usable());
        // schema 关键字段名冻结：面板名 / TabPanel / StackPanel / tabs active_index。
        assert!(json.contains("\"CommitListPanel\""));
        assert!(json.contains("\"TabPanel\""));
        assert!(json.contains("\"active_index\""));
        assert!(json.contains("\"left_dock\""));
        assert!(json.contains("\"bottom_dock\""));
    }

    #[test]
    fn save_then_load_roundtrips_through_temp_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ui-workbench-test-roundtrip-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = LayoutStore::new(&dir);
        let state = sample_workbench_state();

        store.save(&state).expect("save");
        assert!(store.file().is_file(), "layout file written into state dir");
        let loaded = store.load().expect("load");
        assert_eq!(loaded.as_ref(), Some(&state), "restored state identical");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_missing_file_is_none() {
        let dir = std::env::temp_dir().join(format!(
            "ui-workbench-test-missing-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = LayoutStore::new(&dir);
        assert_eq!(store.load().expect("missing file is not an error"), None);
    }

    #[test]
    fn load_corrupt_file_is_invalid_data_error() {
        let dir = std::env::temp_dir().join(format!(
            "ui-workbench-test-corrupt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = LayoutStore::new(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(store.file(), "{ not json").unwrap();
        let err = store.load().expect_err("corrupt json is an error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_creates_missing_state_dir() {
        let dir = std::env::temp_dir()
            .join(format!("ui-workbench-test-mkdir-{}", std::process::id()))
            .join("nested");
        let store = LayoutStore::new(&dir);
        store.save(&sample_workbench_state()).expect("save");
        assert!(store.file().is_file());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn clamped_active_and_usable() {
        let mut state = sample_workbench_state();
        assert!(state.usable());
        state.active_tab = 9;
        assert_eq!(state.clamped_active(), 0, "clamped to last tab");
        state.version = 99;
        assert!(!state.usable(), "version mismatch rejected");
        let empty = WorkbenchState::new(0, Vec::new());
        assert!(!empty.usable());
        assert_eq!(empty.clamped_active(), 0);
    }
}
