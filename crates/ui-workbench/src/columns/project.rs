//! Project 持久化（issue #50）：`<state-dir>/projects.json`。
//!
//! ```json
//! {
//!   "version": 1,
//!   "active_project": "default",
//!   "columns_mode": true,
//!   "projects": [
//!     { "name": "default",
//!       "focused": 0,
//!       "columns": [
//!         { "repo_path": "…", "width": 320.0, "collapsed": false }
//!       ] }
//!   ]
//! }
//! ```
//!
//! 与既有 `workbench-layout.json`（Dock 布局）并列：Project 关注「仓库集合 +
//! 每列绑定的仓库路径 + 列宽与顺序」，Dock 布局仍由 `state.rs` 管理。写入
//! 使用临时文件 + rename 原子替换，解析失败回退默认值（不 panic）。

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::columns::model::{ColumnProject, DEFAULT_PROJECT_NAME};

pub const PROJECTS_FILE_NAME: &str = "projects.json";
pub const PROJECTS_VERSION: u32 = 1;

fn default_project_name() -> String {
    DEFAULT_PROJECT_NAME.to_string()
}

/// `projects.json` 文件 schema。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectsFile {
    pub version: u32,
    #[serde(default = "default_project_name")]
    pub active_project: String,
    /// 上次是否处于分列视图（重启后恢复视图模式）。
    #[serde(default)]
    pub columns_mode: bool,
    #[serde(default)]
    pub projects: Vec<ColumnProject>,
}

impl Default for ProjectsFile {
    fn default() -> Self {
        Self {
            version: PROJECTS_VERSION,
            active_project: DEFAULT_PROJECT_NAME.to_string(),
            columns_mode: false,
            projects: Vec::new(),
        }
    }
}

impl ProjectsFile {
    pub fn project(&self, name: &str) -> Option<&ColumnProject> {
        self.projects.iter().find(|project| project.name == name)
    }

    pub fn active(&self) -> Option<&ColumnProject> {
        self.project(&self.active_project)
            .or_else(|| self.projects.first())
    }

    pub fn project_names(&self) -> Vec<String> {
        self.projects
            .iter()
            .map(|project| project.name.clone())
            .collect()
    }

    pub fn upsert_project(&mut self, project: ColumnProject, make_active: bool) {
        if let Some(existing) = self
            .projects
            .iter_mut()
            .find(|existing| existing.name == project.name)
        {
            *existing = project.clone();
        } else {
            self.projects.push(project.clone());
        }
        if make_active {
            self.active_project = project.name;
        }
    }
}

/// Project 文件存取（原子替换写盘）。
#[derive(Debug, Clone)]
pub struct ProjectStore {
    dir: PathBuf,
}

impl ProjectStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn file(&self) -> PathBuf {
        self.dir.join(PROJECTS_FILE_NAME)
    }

    /// 读 Project 文件；缺失返回默认空文件，损坏返回 `InvalidData`。
    pub fn load(&self) -> io::Result<ProjectsFile> {
        let text = match fs::read_to_string(self.file()) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ProjectsFile::default());
            }
            Err(err) => return Err(err),
        };
        let file: ProjectsFile = serde_json::from_str(&text)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if file.version != PROJECTS_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unsupported projects.json version {} (expected {})",
                    file.version, PROJECTS_VERSION
                ),
            ));
        }
        Ok(file)
    }

    /// 写 Project 文件（临时文件 + rename）。
    pub fn save(&self, file: &ProjectsFile) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_string_pretty(file)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let tmp = self.dir.join(format!("{PROJECTS_FILE_NAME}.tmp"));
        fs::write(&tmp, text)?;
        fs::rename(&tmp, self.file())
    }

    /// 读取失败时的默认文件（损坏文件不阻塞启动；由调用方记录提示）。
    pub fn load_or_default(&self) -> ProjectsFile {
        self.load().unwrap_or_default()
    }

    /// 保存/更新一个 Project 并设为活动 Project；`columns_mode` 写入当前视图模式。
    pub fn save_project(
        &self,
        project: &ColumnProject,
        columns_mode: bool,
        make_active: bool,
    ) -> io::Result<ProjectsFile> {
        let mut file = self.load()?;
        file.columns_mode = columns_mode;
        file.upsert_project(project.clone(), make_active);
        self.save(&file)?;
        Ok(file)
    }

    /// 仅更新当前视图模式（不覆盖项目列布局）。
    pub fn set_columns_mode(&self, columns_mode: bool) -> io::Result<ProjectsFile> {
        let mut file = self.load()?;
        file.columns_mode = columns_mode;
        self.save(&file)?;
        Ok(file)
    }

    /// 切换活动 Project：成功返回其快照；不存在返回 `Ok(None)`。
    pub fn set_active_project(
        &self,
        name: &str,
        columns_mode: Option<bool>,
    ) -> io::Result<Option<ColumnProject>> {
        let mut file = self.load()?;
        let Some(project) = file.project(name).cloned() else {
            return Ok(None);
        };
        file.active_project = name.to_string();
        if let Some(columns_mode) = columns_mode {
            file.columns_mode = columns_mode;
        }
        self.save(&file)?;
        Ok(Some(project))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::model::{ColumnModel, ProjectColumn};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "bosk-columns-project-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn missing_file_loads_default() {
        let dir = temp_dir("missing");
        let store = ProjectStore::new(&dir);
        let file = store.load().expect("missing file is default");
        assert_eq!(file.version, PROJECTS_VERSION);
        assert!(file.projects.is_empty());
        assert!(!file.columns_mode);
        assert_eq!(file.active_project, DEFAULT_PROJECT_NAME);
    }

    #[test]
    fn corrupt_file_is_invalid_data() {
        let dir = temp_dir("corrupt");
        let store = ProjectStore::new(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(store.file(), "{ not json").unwrap();
        let err = store.load().expect_err("corrupt json error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_and_load_project_roundtrip_with_widths_order_collapse_and_name() {
        let dir = temp_dir("roundtrip");
        let store = ProjectStore::new(&dir);
        let mut model = ColumnModel::new();
        model.set_project_name("release");
        let a = std::env::temp_dir().join("bosk-project-a");
        let b = std::env::temp_dir().join("bosk-project-b");
        let c = std::env::temp_dir().join("bosk-project-c");
        model.add_column(&a, Some(411.0));
        model.add_column(&b, Some(255.5));
        model.add_column(&c, Some(302.0));
        model.collapse(1);
        model.focus(2);

        let project = model.to_project();
        store
            .save_project(&project, true, true)
            .expect("save project");
        assert!(store.file().is_file());
        let loaded = store.load().expect("load project");
        assert!(loaded.columns_mode);
        assert_eq!(loaded.active_project, "release");
        let restored = loaded.active().expect("active project");
        assert_eq!(restored.name, "release");
        assert_eq!(restored.focused, Some(2));

        let restored_model = ColumnModel::from_project(restored);
        assert_eq!(restored_model.project_name(), "release");
        assert_eq!(restored_model.len(), 3);
        assert_eq!(restored_model.entry(0).unwrap().width, 411.0);
        assert_eq!(restored_model.entry(1).unwrap().width, 255.5);
        assert!(restored_model.entry(1).unwrap().collapsed);
        assert_eq!(restored_model.entry(2).unwrap().width, 302.0);
        assert_eq!(restored_model.focused_index(), Some(2));
        let paths: Vec<PathBuf> = restored_model
            .entries()
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        assert_eq!(
            paths,
            vec![
                crate::repo_list::model::normalize_absolute_path(&a),
                crate::repo_list::model::normalize_absolute_path(&b),
                crate::repo_list::model::normalize_absolute_path(&c),
            ]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn switcheroo_active_project_restores_named_snapshot() {
        let dir = temp_dir("switch");
        let store = ProjectStore::new(&dir);
        let a = ColumnProject::new(
            "alpha",
            vec![ProjectColumn {
                repo_path: "C:/repos/a".to_string(),
                width: 300.0,
                collapsed: false,
            }],
            Some(0),
        );
        let b = ColumnProject::new(
            "beta",
            vec![
                ProjectColumn {
                    repo_path: "C:/repos/b1".to_string(),
                    width: 250.0,
                    collapsed: false,
                },
                ProjectColumn {
                    repo_path: "C:/repos/b2".to_string(),
                    width: 450.0,
                    collapsed: true,
                },
            ],
            Some(0),
        );
        store.save_project(&a, true, true).unwrap();
        store.save_project(&b, false, false).unwrap();
        let active = store
            .set_active_project("beta", Some(true))
            .unwrap()
            .expect("beta exists");
        assert_eq!(active.name, "beta");
        let loaded = store.load().unwrap();
        assert_eq!(loaded.active_project, "beta");
        assert!(loaded.columns_mode);
        assert_eq!(loaded.project_names(), vec!["alpha", "beta"]);
        let active = loaded.active().unwrap();
        assert_eq!(active.columns.len(), 2);
        assert_eq!(active.columns[1].width, 450.0);
        assert!(active.columns[1].collapsed);
        assert!(store.set_active_project("missing", None).unwrap().is_none());
        fs::remove_dir_all(&dir).ok();
    }
}
